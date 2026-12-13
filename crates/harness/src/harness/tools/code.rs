// Copyright (C) 2026 Impala Systems, Inc.
// SPDX-License-Identifier: AGPL-3.0-only

#[allow(unused_imports)]
use crate::talon;

use super::*;
use base64::engine::general_purpose;
use std::collections::HashSet;
use std::fmt;
use std::future::Future;
use std::io::{self, Read, Write};
use std::sync::{
    atomic::{AtomicUsize, Ordering},
    OnceLock,
};
use std::time::Instant;

#[path = "code_value.rs"]
mod code_value;
use code_value::{result as bounded_monty_json, tool_args as monty_object_to_json};

pub fn register(registry: &mut ToolRegistry, spec: &manifests::AgentSpec, config: &Config) {
    if has_capability_action(spec, "code", "run")
        && global_capability_allowed(config, "code", "run")
    {
        registry.register_builtin(
            super::RUN_PYTHON_CODE_TOOL,
            "Run Python code in Monty, a restricted interpreter for agent-written code. Monty runs in an isolated subprocess of the current Talon binary; set TALON_MONTY_BIN to use an external runtime instead. Host filesystem, environment, and network access are not available; declared Talon files/artifacts may be mounted under /talon/input and outputs written under /talon/output are persisted as session artifacts. Code may call Talon native tools with talon_tool(name, args), except run_python_code itself. Arguments passed to talon_tool are capped at 1 MiB; use declared file/artifact mounts for larger data.",
            json!({
                "type": "object",
                "properties": {
                    "code": { "type": "string", "description": "Python code to execute. The value of the final expression is returned when present. The combined code and inputs payload is capped at 1 MiB, and the serialized result is capped at 1 MiB." },
                    "inputs": {
                        "type": "object",
                        "description": "Optional JSON object exposed as Python globals before execution. Inputs are limited to 64 levels and 100,000 values.",
                        "additionalProperties": true
                    },
                    "mounts": {
                        "type": "array",
                        "description": "Optional Talon file:// or artifact:// handles to materialize read-only under /talon/input.",
                        "items": {
                            "type": "object",
                            "properties": {
                                "uri": { "type": "string", "description": "file:// or artifact:// URI to mount." },
                                "mount_path": { "type": "string", "description": "Relative path under /talon/input. Defaults to a safe name derived from the URI." }
                            },
                            "required": ["uri"]
                        }
                    },
                    "persist_outputs": {
                        "type": "boolean",
                        "description": "Whether files written under /talon/output should be persisted as session artifacts. Defaults to true."
                    },
                    "timeout_ms": { "type": "integer", "description": "Maximum execution time in milliseconds. Defaults to 1000 and is capped at 30000." },
                    "memory_bytes": { "type": "integer", "description": "Approximate heap memory cap in bytes. Defaults to 16777216 and is capped at 134217728." }
                },
                "required": ["code"]
            }),
        );
    }
}

pub async fn execute(
    config: &Config,
    cp: &ControlPlane,
    current_namespace: &str,
    current_agent: &str,
    current_session: &str,
    spec: &manifests::AgentSpec,
    name: &str,
    args: &Value,
) -> Result<Option<ToolOutput>> {
    if name != super::RUN_PYTHON_CODE_TOOL {
        return Ok(None);
    }
    if !global_capability_allowed(config, "code", "run") {
        return Err(anyhow!(
            "capability 'code:run' is disabled by deployment configuration"
        ));
    }
    require_capability(spec, "code", "run")?;
    run_python_code_tool(
        config,
        cp,
        current_namespace,
        current_agent,
        current_session,
        spec,
        args,
    )
    .await
    .map(ToolOutput::text)
    .map(Some)
}

const TALON_TOOL_FUNCTION: &str = "talon_tool";
const CODE_INPUT_MOUNT: &str = "/talon/input";
const CODE_OUTPUT_MOUNT: &str = "/talon/output";
const MAX_CODE_MOUNTS: usize = 25;
const MAX_CODE_INPUT_BYTES: u64 = 25 * 1024 * 1024;
const MAX_CODE_OUTPUT_FILES: usize = 100;
const MAX_CODE_OUTPUT_BYTES: u64 = 25 * 1024 * 1024;
const MAX_CODE_OUTPUT_ENTRIES: usize = 100;
const MAX_CODE_STDOUT_BYTES: usize = 1024 * 1024;
const MAX_CODE_STDERR_BYTES: usize = 1024 * 1024;
const MAX_CODE_RESULT_BYTES: usize = 1024 * 1024;
const CODE_CAPTURE_OVERHEAD_BYTES: usize =
    MAX_CODE_STDOUT_BYTES + MAX_CODE_STDERR_BYTES + (MAX_CODE_RESULT_BYTES * 2);
const MAX_CODE_INLINE_REQUEST_BYTES: usize = 1024 * 1024;
const MAX_CODE_INPUT_DEPTH: usize = 64;
const MAX_CODE_INPUT_NODES: usize = 100_000;
const CODE_INLINE_REQUEST_JSON_OVERHEAD_BYTES: usize = 64;
const DEFAULT_CODE_MAX_CONCURRENT_RUNS: usize = 1;
const DEFAULT_CODE_MEMORY_BUDGET_BYTES: usize = 256 * 1024 * 1024;
const DEFAULT_CODE_QUEUE_TIMEOUT_MS: u64 = 30_000;
const DEFAULT_CODE_MAX_QUEUED_RUNS: usize = 8;
const DEFAULT_CODE_MAX_TOOL_CALLS: usize = 16;
const CODE_RUNTIME_OVERHEAD_BYTES: usize = 64 * 1024 * 1024;
const MAX_CODE_CONCURRENT_RUNS: usize = 1_024;
const MAX_CODE_MEMORY_BUDGET_BYTES: usize = 1024 * 1024 * 1024;
const MAX_CODE_QUEUED_RUNS: usize = 10_000;

static CODE_EXECUTION_LIMITER: OnceLock<CodeExecutionLimiter> = OnceLock::new();

struct CodeMountBundle {
    _temp_dir: tempfile::TempDir,
    output_dir: PathBuf,
    mounts: Vec<monty_pool::MountSpec>,
    mounted_inputs: Vec<Value>,
}

struct CodeRunContext {
    deadline: Instant,
    tool_calls: Arc<AtomicUsize>,
    max_tool_calls: usize,
}

async fn run_code_phase<T, F>(deadline: Instant, phase: &'static str, future: F) -> Result<T>
where
    F: Future<Output = Result<T>>,
{
    tokio::time::timeout_at(tokio::time::Instant::from_std(deadline), future)
        .await
        .map_err(|_| {
            anyhow::Error::new(CodeDeadlineExceeded).context(format!("{phase} timed out"))
        })?
}

fn check_code_deadline(deadline: Instant, phase: &'static str) -> Result<()> {
    if Instant::now() >= deadline {
        return Err(anyhow::Error::new(CodeDeadlineExceeded).context(format!("{phase} timed out")));
    }
    Ok(())
}

#[derive(Clone)]
struct CodeOutputCapture {
    stdout: String,
    stderr: String,
    stdout_bytes: usize,
    stderr_bytes: usize,
    truncated_stdout: bool,
    truncated_stderr: bool,
}

impl CodeOutputCapture {
    fn new() -> Self {
        Self {
            stdout: String::new(),
            stderr: String::new(),
            stdout_bytes: 0,
            stderr_bytes: 0,
            truncated_stdout: false,
            truncated_stderr: false,
        }
    }

    fn push(&mut self, stream: monty_types::PrintStream, text: &str) {
        let (output, used, limit, truncated) = match stream {
            monty_types::PrintStream::Stdout => (
                &mut self.stdout,
                &mut self.stdout_bytes,
                MAX_CODE_STDOUT_BYTES,
                &mut self.truncated_stdout,
            ),
            monty_types::PrintStream::Stderr => (
                &mut self.stderr,
                &mut self.stderr_bytes,
                MAX_CODE_STDERR_BYTES,
                &mut self.truncated_stderr,
            ),
        };
        let remaining = limit.saturating_sub(*used);
        if remaining == 0 {
            *truncated = true;
            return;
        }
        let mut end = text.len().min(remaining);
        while end > 0 && !text.is_char_boundary(end) {
            end -= 1;
        }
        output.push_str(&text[..end]);
        *used += end;
        if end < text.len() {
            *truncated = true;
        }
    }

    fn truncated(&self) -> bool {
        self.truncated_stdout || self.truncated_stderr
    }

    fn finish(mut self) -> (String, String) {
        if self.truncated_stdout {
            self.stdout.push_str("\n...[stdout truncated at 1 MiB]");
        }
        if self.truncated_stderr {
            self.stderr.push_str("\n...[stderr truncated at 1 MiB]");
        }
        (self.stdout, self.stderr)
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
struct CodeExecutionConfig {
    max_concurrent_runs: usize,
    memory_budget_bytes: usize,
    queue_timeout: Duration,
    max_queued_runs: usize,
    max_tool_calls: usize,
}

impl CodeExecutionConfig {
    fn from_env() -> Self {
        Self::from_getter(|name| std::env::var(name).ok())
    }

    fn from_getter<F>(mut get: F) -> Self
    where
        F: FnMut(&str) -> Option<String>,
    {
        Self {
            max_concurrent_runs: env_positive_usize(
                &mut get,
                "TALON_CODE_MAX_CONCURRENT_RUNS",
                DEFAULT_CODE_MAX_CONCURRENT_RUNS,
            )
            .min(MAX_CODE_CONCURRENT_RUNS),
            memory_budget_bytes: env_positive_usize(
                &mut get,
                "TALON_CODE_MEMORY_BUDGET_BYTES",
                DEFAULT_CODE_MEMORY_BUDGET_BYTES,
            )
            .min(MAX_CODE_MEMORY_BUDGET_BYTES),
            queue_timeout: Duration::from_millis(env_positive_u64(
                &mut get,
                "TALON_CODE_QUEUE_TIMEOUT_MS",
                DEFAULT_CODE_QUEUE_TIMEOUT_MS,
            )),
            max_queued_runs: env_usize(
                &mut get,
                "TALON_CODE_MAX_QUEUED_RUNS",
                DEFAULT_CODE_MAX_QUEUED_RUNS,
            )
            .min(MAX_CODE_QUEUED_RUNS),
            max_tool_calls: env_positive_usize(
                &mut get,
                "TALON_CODE_MAX_TOOL_CALLS",
                DEFAULT_CODE_MAX_TOOL_CALLS,
            ),
        }
    }
}

struct CodeExecutionLimiter {
    config: CodeExecutionConfig,
    cpu_slots: Arc<tokio::sync::Semaphore>,
    memory_bytes: Arc<tokio::sync::Semaphore>,
    queued_or_active: Arc<AtomicUsize>,
}

impl CodeExecutionLimiter {
    fn new(config: CodeExecutionConfig) -> Self {
        Self {
            cpu_slots: Arc::new(tokio::sync::Semaphore::new(config.max_concurrent_runs)),
            memory_bytes: Arc::new(tokio::sync::Semaphore::new(config.memory_budget_bytes)),
            queued_or_active: Arc::new(AtomicUsize::new(0)),
            config,
        }
    }

    async fn acquire(&self, requested_memory_bytes: usize) -> Result<CodeExecutionReservation> {
        let reservation_bytes = code_memory_reservation_bytes(requested_memory_bytes)?;
        if reservation_bytes > self.config.memory_budget_bytes {
            tracing::warn!(
                requested_memory_bytes,
                reservation_bytes,
                memory_budget_bytes = self.config.memory_budget_bytes,
                "rejected Monty code execution that exceeds the worker memory budget"
            );
            return Err(anyhow!(
                "code execution capacity unavailable: requested {} bytes exceeds the worker's {} byte code memory budget",
                reservation_bytes,
                self.config.memory_budget_bytes
            ));
        }

        let max_occupancy = self
            .config
            .max_concurrent_runs
            .saturating_add(self.config.max_queued_runs);
        self.queued_or_active
            .fetch_update(Ordering::AcqRel, Ordering::Acquire, |current| {
                (current < max_occupancy).then_some(current + 1)
            })
            .map_err(|_| {
                tracing::warn!(
                    max_occupancy,
                    queued_or_active = self.queued_or_active.load(Ordering::Acquire),
                    "rejected Monty code execution because the worker queue is full"
                );
                anyhow!("code execution capacity unavailable: worker queue is full; retry later")
            })?;
        let occupancy_guard = CodeOccupancyGuard {
            counter: self.queued_or_active.clone(),
        };
        let started = Instant::now();
        let cpu_slot = match tokio::time::timeout(
            self.config.queue_timeout,
            self.cpu_slots.clone().acquire_owned(),
        )
        .await
        {
            Ok(Ok(permit)) => permit,
            Ok(Err(_)) | Err(_) => {
                tracing::warn!(
                    queue_timeout_ms = self.config.queue_timeout.as_millis() as u64,
                    queued_or_active = self.queued_or_active.load(Ordering::Acquire),
                    "timed out waiting for a Monty code execution slot"
                );
                return Err(anyhow!(
                    "code execution capacity unavailable: waited {} ms for a worker slot; retry later",
                    self.config.queue_timeout.as_millis()
                ));
            }
        };
        let remaining = self.config.queue_timeout.saturating_sub(started.elapsed());
        let memory_permit = match tokio::time::timeout(
            remaining,
            self.memory_bytes
                .clone()
                .acquire_many_owned(reservation_bytes as u32),
        )
        .await
        {
            Ok(Ok(permit)) => permit,
            Ok(Err(_)) | Err(_) => {
                drop(cpu_slot);
                tracing::warn!(
                    queue_timeout_ms = self.config.queue_timeout.as_millis() as u64,
                    queued_or_active = self.queued_or_active.load(Ordering::Acquire),
                    "timed out waiting for a Monty code execution memory reservation"
                );
                return Err(anyhow!(
                    "code execution capacity unavailable: waited {} ms for worker memory; retry later",
                    self.config.queue_timeout.as_millis()
                ));
            }
        };
        let queue_wait_ms = started.elapsed().as_millis() as u64;
        tracing::info!(
            requested_memory_bytes,
            reservation_bytes,
            queue_wait_ms,
            queued_or_active = self.queued_or_active.load(Ordering::Acquire),
            "admitted Monty code execution"
        );
        Ok(CodeExecutionReservation {
            _cpu_slot: cpu_slot,
            _memory_permit: memory_permit,
            _occupancy_guard: occupancy_guard,
            queue_wait_ms,
            reservation_bytes,
        })
    }
}

struct CodeOccupancyGuard {
    counter: Arc<AtomicUsize>,
}

impl Drop for CodeOccupancyGuard {
    fn drop(&mut self) {
        self.counter.fetch_sub(1, Ordering::AcqRel);
    }
}

struct CodeExecutionReservation {
    _cpu_slot: tokio::sync::OwnedSemaphorePermit,
    _memory_permit: tokio::sync::OwnedSemaphorePermit,
    _occupancy_guard: CodeOccupancyGuard,
    queue_wait_ms: u64,
    reservation_bytes: usize,
}

fn code_execution_limiter() -> &'static CodeExecutionLimiter {
    CODE_EXECUTION_LIMITER
        .get_or_init(|| CodeExecutionLimiter::new(CodeExecutionConfig::from_env()))
}

fn code_memory_reservation_bytes(requested_memory_bytes: usize) -> Result<usize> {
    requested_memory_bytes
        .checked_add(CODE_RUNTIME_OVERHEAD_BYTES)
        .and_then(|value| value.checked_add(MAX_CODE_INPUT_BYTES as usize))
        .and_then(|value| value.checked_add(MAX_CODE_OUTPUT_BYTES as usize))
        .and_then(|value| value.checked_add(CODE_CAPTURE_OVERHEAD_BYTES))
        .ok_or_else(|| anyhow!("code memory reservation overflowed"))
}

fn env_usize<F>(get: &mut F, name: &str, default: usize) -> usize
where
    F: FnMut(&str) -> Option<String>,
{
    get(name)
        .and_then(|value| value.parse::<usize>().ok())
        .unwrap_or(default)
}

fn env_positive_usize<F>(get: &mut F, name: &str, default: usize) -> usize
where
    F: FnMut(&str) -> Option<String>,
{
    env_usize(get, name, default).max(1)
}

fn env_positive_u64<F>(get: &mut F, name: &str, default: u64) -> u64
where
    F: FnMut(&str) -> Option<String>,
{
    get(name)
        .and_then(|value| value.parse::<u64>().ok())
        .filter(|value| *value > 0)
        .unwrap_or(default)
}

#[derive(Debug)]
struct CodeDeadlineExceeded;

impl std::fmt::Display for CodeDeadlineExceeded {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter.write_str("code execution deadline exceeded")
    }
}

impl std::error::Error for CodeDeadlineExceeded {}

struct CodeExecutionTelemetry {
    started: Instant,
    requested_memory_bytes: usize,
    reserved_memory_bytes: Option<usize>,
    queue_wait_ms: Option<u64>,
    mounted_input_bytes: u64,
    output_bytes: u64,
    output_files: usize,
    finished: bool,
}

impl CodeExecutionTelemetry {
    fn new(requested_memory_bytes: usize) -> Self {
        Self {
            started: Instant::now(),
            requested_memory_bytes,
            reserved_memory_bytes: None,
            queue_wait_ms: None,
            mounted_input_bytes: 0,
            output_bytes: 0,
            output_files: 0,
            finished: false,
        }
    }

    fn finish(&mut self, outcome: &'static str) {
        if self.finished {
            return;
        }
        self.finished = true;
        let fields = tracing::info_span!(
            "monty_code_execution",
            outcome,
            duration_ms = self.started.elapsed().as_millis() as u64,
            requested_memory_bytes = self.requested_memory_bytes,
            reserved_memory_bytes = self.reserved_memory_bytes.unwrap_or_default(),
            queue_wait_ms = self.queue_wait_ms.unwrap_or_default(),
            mounted_input_bytes = self.mounted_input_bytes,
            output_bytes = self.output_bytes,
            output_files = self.output_files,
        );
        let _entered = fields.enter();
        if outcome == "success" {
            tracing::info!("completed Monty code execution");
        } else {
            tracing::warn!("Monty code execution ended without success");
        }
    }
}

impl Drop for CodeExecutionTelemetry {
    fn drop(&mut self) {
        if !self.finished {
            self.finish("cancelled");
        }
    }
}

fn code_error_outcome(error: &anyhow::Error) -> &'static str {
    let message = error.to_string();
    if message.contains("deadline exceeded") || message.contains("timed out") {
        "timeout"
    } else if message.contains("capacity unavailable") {
        "capacity_rejected"
    } else if message.contains("mount") || message.contains("mounted") {
        "mount_failed"
    } else if message.contains("output") || message.contains("artifact") {
        "output_failed"
    } else if message.contains("tool bridge") || message.contains("Talon tool") {
        "tool_bridge_failed"
    } else {
        "monty_failed"
    }
}

async fn run_python_code_tool(
    config: &Config,
    cp: &ControlPlane,
    current_namespace: &str,
    current_agent: &str,
    current_session: &str,
    spec: &manifests::AgentSpec,
    args: &Value,
) -> Result<String> {
    let code_value = req_str(args, "code")?;
    validate_code_inline_request(args, code_value)?;
    let code = code_value.to_string();
    let mut inputs = monty_inputs_from_args(args)?;
    if inputs.iter().any(|(name, _)| name == TALON_TOOL_FUNCTION) {
        return Err(anyhow!(
            "input name '{}' is reserved for Talon tool calls",
            TALON_TOOL_FUNCTION
        ));
    }
    inputs.push((
        TALON_TOOL_FUNCTION.to_string(),
        monty_types::MontyObject::function(
            TALON_TOOL_FUNCTION,
            Some("Call a permitted Talon native tool: talon_tool(name, args={}).".to_string()),
        ),
    ));
    let timeout_ms = opt_u64(args, "timeout_ms").unwrap_or(1000).clamp(1, 30_000);
    let memory_bytes = opt_u64(args, "memory_bytes")
        .unwrap_or(16 * 1024 * 1024)
        .clamp(1, 128 * 1024 * 1024) as usize;
    let persist_outputs = args
        .get("persist_outputs")
        .and_then(Value::as_bool)
        .unwrap_or(true);
    let mut telemetry = CodeExecutionTelemetry::new(memory_bytes);
    let limiter = code_execution_limiter();
    let reservation = match limiter.acquire(memory_bytes).await {
        Ok(reservation) => reservation,
        Err(error) => {
            telemetry.finish(code_error_outcome(&error));
            return Err(error);
        }
    };
    telemetry.queue_wait_ms = Some(reservation.queue_wait_ms);
    telemetry.reserved_memory_bytes = Some(reservation.reservation_bytes);
    let deadline = Instant::now() + Duration::from_millis(timeout_ms);

    let run = async {
        let CodeMountBundle {
            _temp_dir,
            output_dir,
            mounts,
            mounted_inputs,
        } = run_code_phase(
            deadline,
            "Monty mount preparation",
            prepare_code_mounts(
                config,
                cp,
                current_namespace,
                current_agent,
                current_session,
                spec,
                args,
            ),
        )
        .await
        .map_err(|error| anyhow!("Monty mount preparation failed: {error}"))?;
        telemetry.mounted_input_bytes = mounted_inputs
            .iter()
            .filter_map(|input| input.get("sizeBytes").and_then(Value::as_u64))
            .sum();
        let context = CodeRunContext {
            deadline,
            tool_calls: Arc::new(AtomicUsize::new(0)),
            max_tool_calls: limiter.config.max_tool_calls,
        };
        let mut result = run_code_phase(
            deadline,
            "Monty execution",
            run_monty_python(
                config,
                cp,
                current_namespace,
                current_agent,
                current_session,
                spec,
                code,
                inputs,
                mounts,
                &output_dir,
                context,
                timeout_ms,
                memory_bytes,
            ),
        )
        .await
        .map_err(|error| anyhow!("Monty execution failed: {error}"))?;
        check_code_deadline(deadline, "Monty output statistics")?;
        let (output_bytes, output_files) = code_output_stats(&output_dir)?;
        check_code_deadline(deadline, "Monty output statistics")?;
        let outputs = if persist_outputs {
            run_code_phase(
                deadline,
                "Monty output persistence",
                persist_code_outputs(
                    cp,
                    current_namespace,
                    current_agent,
                    current_session,
                    &output_dir,
                ),
            )
            .await
            .map_err(|error| anyhow!("output persistence failed: {error}"))?
        } else {
            Vec::new()
        };
        check_code_deadline(deadline, "Monty output serialization")?;
        telemetry.output_bytes = output_bytes;
        telemetry.output_files = output_files;
        if let Some(object) = result.as_object_mut() {
            object.insert("mountedInputs".to_string(), json!(mounted_inputs));
            object.insert("outputMount".to_string(), json!(CODE_OUTPUT_MOUNT));
            object.insert("outputs".to_string(), json!(outputs));
        }
        let serialized = serde_json::to_string_pretty(&result)?;
        check_code_deadline(deadline, "Monty output serialization")?;
        Ok::<_, anyhow::Error>(serialized)
    };

    let result = match tokio::time::timeout_at(tokio::time::Instant::from_std(deadline), run).await
    {
        Ok(Ok(result)) => {
            telemetry.finish("success");
            Ok(result)
        }
        Ok(Err(error)) => {
            telemetry.finish(code_error_outcome(&error));
            Err(error)
        }
        Err(_) => {
            let error = anyhow!(CodeDeadlineExceeded);
            telemetry.finish("timeout");
            Err(error)
        }
    };
    drop(reservation);
    result
}

impl CodeRunContext {
    fn remaining(&self) -> Result<Duration> {
        self.deadline
            .checked_duration_since(Instant::now())
            .filter(|duration| !duration.is_zero())
            .ok_or_else(|| anyhow::Error::new(CodeDeadlineExceeded))
    }

    fn reserve_tool_call(&self) -> Result<()> {
        self.tool_calls
            .fetch_update(Ordering::AcqRel, Ordering::Acquire, |current| {
                (current < self.max_tool_calls).then_some(current + 1)
            })
            .map_err(|_| {
                anyhow!(
                    "Talon tool bridge exceeded the {} call limit for one code execution",
                    self.max_tool_calls
                )
            })?;
        self.remaining()?;
        Ok(())
    }
}

async fn run_monty_python(
    config: &Config,
    cp: &ControlPlane,
    current_namespace: &str,
    current_agent: &str,
    current_session: &str,
    spec: &manifests::AgentSpec,
    code: String,
    inputs: Vec<(String, monty_types::MontyObject)>,
    mounts: Vec<monty_pool::MountSpec>,
    output_dir: &Path,
    context: CodeRunContext,
    timeout_ms: u64,
    memory_bytes: usize,
) -> Result<Value> {
    let input_names = inputs
        .iter()
        .map(|(name, _)| name.clone())
        .collect::<Vec<_>>();
    let limits = monty_types::ResourceLimits::default()
        .max_feed_duration(Duration::from_millis(timeout_ms))
        .max_memory(memory_bytes);
    let monty_binary = std::env::var_os("TALON_MONTY_BIN")
        .map(std::path::PathBuf::from)
        .map(Ok)
        .unwrap_or_else(|| {
            std::env::current_exe().map_err(|err| {
                anyhow!(
                    "unable to locate the current Talon executable for the embedded Monty worker: {err}; set TALON_MONTY_BIN to an external monty runtime"
                )
            })
        })?;
    let remaining = context.remaining()?;
    let mut pool_config = monty_pool::PoolConfig::subprocess(monty_binary);
    pool_config.min_processes = 0;
    pool_config.max_processes = 1;
    pool_config.request_timeout = Some(remaining.saturating_add(Duration::from_secs(1)));
    pool_config.checkout_timeout = Some(remaining.min(Duration::from_secs(5)));
    let pool = monty_pool::Pool::new(pool_config).await.map_err(|err| {
        anyhow!(
            "failed to start Monty runtime: {err}. The current Talon binary contains the embedded worker; set TALON_MONTY_BIN to an external monty runtime to override it"
        )
    })?;
    let repl = monty_pool::ReplConfig {
        script_name: "agent_code.py".to_string(),
        limits: Some(limits),
        ..Default::default()
    };
    let mut session = run_code_phase(context.deadline, "Monty checkout", async {
        pool.checkout(&repl).await.map_err(anyhow::Error::from)
    })
    .await?;
    let capture = Arc::new(std::sync::Mutex::new(CodeOutputCapture::new()));
    let capture_for_print = Arc::clone(&capture);
    let mut on_print = monty_pool::on_print_sync(move |stream, text| {
        if let Ok(mut capture) = capture_for_print.lock() {
            capture.push(stream, text);
        }
    });
    let mut event = session
        .feed(&code, inputs, mounts, true, &mut on_print)
        .await?;
    if capture
        .lock()
        .map(|capture| capture.truncated())
        .unwrap_or(true)
    {
        return Err(anyhow!(
            "Monty stdout/stderr capture exceeded 1 MiB per stream; [stdout truncated at 1 MiB] or [stderr truncated at 1 MiB]"
        ));
    }
    let result = loop {
        match event {
            monty_pool::TurnEvent::Complete(value) => break value,
            monty_pool::TurnEvent::FunctionCall {
                function_name,
                args,
                object_id,
                ..
            } => {
                let value = match call_talon_tool(
                    config,
                    cp,
                    current_namespace,
                    current_agent,
                    current_session,
                    spec,
                    &context,
                    &function_name,
                    args,
                    object_id.is_some(),
                )
                .await
                {
                    Ok(value) => monty_pool::ResumeValue::Return(value),
                    Err(error) if error.downcast_ref::<CodeDeadlineExceeded>().is_some() => {
                        return Err(error);
                    }
                    Err(error) => monty_pool::ResumeValue::Error(monty_types::MontyException::new(
                        monty_types::ExcType::RuntimeError,
                        Some(error.to_string()),
                    )),
                };
                event = session.resume(value, &mut on_print).await?;
                if capture
                    .lock()
                    .map(|capture| capture.truncated())
                    .unwrap_or(true)
                {
                    return Err(anyhow!(
                        "Monty stdout/stderr capture exceeded 1 MiB per stream; [stdout truncated at 1 MiB] or [stderr truncated at 1 MiB]"
                    ));
                }
            }
            monty_pool::TurnEvent::OsCall { function_name, .. } => {
                if let Some(next) = session.resume_from_mounts(&mut on_print).await? {
                    event = next;
                } else {
                    return Err(anyhow!(
                        "Monty code requested OS operation '{function_name}', but only filesystem access under {CODE_INPUT_MOUNT} and {CODE_OUTPUT_MOUNT} is available"
                    ));
                }
                enforce_code_output_entry_limit(output_dir)?;
                if capture
                    .lock()
                    .map(|capture| capture.truncated())
                    .unwrap_or(true)
                {
                    return Err(anyhow!(
                        "Monty stdout/stderr capture exceeded 1 MiB per stream; [stdout truncated at 1 MiB] or [stderr truncated at 1 MiB]"
                    ));
                }
            }
            monty_pool::TurnEvent::NameLookup { name, .. } => {
                let known_inputs = if input_names.is_empty() {
                    "no inputs were provided".to_string()
                } else {
                    format!("available inputs: {}", input_names.join(", "))
                };
                return Err(anyhow!(
                    "Monty code requested unknown name '{name}'; {known_inputs}"
                ));
            }
            monty_pool::TurnEvent::ResolveFutures { .. } => {
                return Err(anyhow!(
                    "Monty code suspended on external futures, but external futures are disabled for this tool"
                ));
            }
        }
    };
    drop(on_print);
    let (stdout, stderr) = capture
        .lock()
        .map_err(|_| anyhow!("Monty output capture mutex was poisoned"))?
        .clone()
        .finish();
    session.finish().await?;
    // Preflight the arena and bound JSON expansion before Monty's repr builder
    // can allocate its own container traversal state.
    let result_value = bounded_monty_json(&result)?;
    let result_text = bounded_monty_display(&result)?;
    Ok(json!({
        "ok": true,
        "runtime": "monty",
        "language": "python",
        "stdout": stdout,
        "stderr": stderr,
        "result": result_text,
        "value": result_value,
        "inputMount": CODE_INPUT_MOUNT,
    }))
}

async fn prepare_code_mounts(
    config: &Config,
    cp: &ControlPlane,
    current_namespace: &str,
    current_agent: &str,
    current_session: &str,
    spec: &manifests::AgentSpec,
    args: &Value,
) -> Result<CodeMountBundle> {
    let temp_dir = tempfile::Builder::new()
        .prefix("talon-code-")
        .tempdir()
        .map_err(|err| anyhow!("failed to create code mount tempdir: {err}"))?;
    let input_dir = temp_dir.path().join("input");
    let output_dir = temp_dir.path().join("output");
    fs::create_dir_all(&input_dir)?;
    fs::create_dir_all(&output_dir)?;

    let requested = args
        .get("mounts")
        .and_then(Value::as_array)
        .cloned()
        .unwrap_or_default();
    if requested.len() > MAX_CODE_MOUNTS {
        return Err(anyhow!(
            "mounts exceeds maximum of {} entries",
            MAX_CODE_MOUNTS
        ));
    }

    let mut total_input_bytes = 0_u64;
    let mut mounted_inputs = Vec::new();
    let mut seen_mount_paths = HashSet::new();
    for (index, mount) in requested.iter().enumerate() {
        let object = mount
            .as_object()
            .ok_or_else(|| anyhow!("mounts[{index}] must be an object"))?;
        let uri = object
            .get("uri")
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|value| !value.is_empty())
            .ok_or_else(|| anyhow!("mounts[{index}].uri is required"))?;
        let mount_path = object
            .get("mount_path")
            .and_then(Value::as_str)
            .map(validate_code_mount_path)
            .transpose()?
            .unwrap_or_else(|| default_code_mount_path(uri, index));
        if !seen_mount_paths.insert(mount_path.clone()) {
            return Err(anyhow!(
                "mount_path '{}' is used more than once",
                mount_path.display()
            ));
        }
        let remaining_input_bytes = MAX_CODE_INPUT_BYTES.saturating_sub(total_input_bytes);
        let (bytes, media_type, source_kind) = read_code_mount_source(
            config,
            cp,
            current_namespace,
            current_agent,
            current_session,
            spec,
            uri,
            remaining_input_bytes,
        )
        .await?;
        total_input_bytes = total_input_bytes
            .checked_add(bytes.len() as u64)
            .ok_or_else(|| anyhow!("mounted input byte count overflowed"))?;
        if total_input_bytes > MAX_CODE_INPUT_BYTES {
            return Err(anyhow!(
                "mounted inputs exceed {} byte limit",
                MAX_CODE_INPUT_BYTES
            ));
        }
        let target = input_dir.join(&mount_path);
        if let Some(parent) = target.parent() {
            fs::create_dir_all(parent)?;
        }
        fs::write(&target, &bytes)?;
        mounted_inputs.push(json!({
            "uri": uri,
            "mountPath": code_virtual_mount_path(CODE_INPUT_MOUNT, &mount_path),
            "mediaType": media_type,
            "sizeBytes": bytes.len(),
            "source": source_kind,
        }));
    }

    let input_mount = monty_pool::MountSpec::new(
        CODE_INPUT_MOUNT,
        input_dir,
        monty_pool::MountSpecMode::ReadOnly,
    )
    .map_err(|error| anyhow!("failed to configure Monty input mount: {error}"))?;
    let mut output_mount = monty_pool::MountSpec::new(
        CODE_OUTPUT_MOUNT,
        output_dir.clone(),
        monty_pool::MountSpecMode::ReadWrite,
    )
    .map_err(|error| anyhow!("failed to configure Monty output mount: {error}"))?;
    output_mount.write_bytes_limit = Some(MAX_CODE_OUTPUT_BYTES);

    Ok(CodeMountBundle {
        _temp_dir: temp_dir,
        output_dir,
        mounts: vec![input_mount, output_mount],
        mounted_inputs,
    })
}

async fn read_code_mount_source(
    config: &Config,
    cp: &ControlPlane,
    current_namespace: &str,
    current_agent: &str,
    current_session: &str,
    spec: &manifests::AgentSpec,
    uri: &str,
    max_bytes: u64,
) -> Result<(Vec<u8>, String, &'static str)> {
    if uri.starts_with("file://") {
        super::dispatch::require_global_capability(config, "files", "read")?;
        require_file_read(spec)?;
        let (namespace, path) = parse_file_uri(uri)?;
        let namespace = if namespace == "current" {
            current_namespace.to_string()
        } else {
            namespace
        };
        files::require_file_namespace(spec, current_namespace, &namespace, true)?;
        let file = find_file_by_path(cp, &namespace, &path)
            .await?
            .ok_or_else(|| anyhow!("File '{}' not found", path))?;
        let object_key = file
            .status
            .as_ref()
            .and_then(|status| status.object_ref.as_ref())
            .map(|object_ref| object_ref.key.as_str())
            .ok_or_else(|| anyhow!("File has no objectRef"))?;
        preflight_code_mount_size(cp, object_key, max_bytes).await?;
        let media_type = file
            .spec
            .as_ref()
            .map(|spec| spec.media_type.clone())
            .unwrap_or_else(|| "application/octet-stream".to_string());
        Ok((read_file_bytes(cp, &file).await?, media_type, "file"))
    } else if uri.starts_with("artifact://") {
        let (_, artifact) =
            resolve_artifact_uri(cp, current_agent, current_session, uri, OP_READ).await?;
        let object_ref = artifact
            .object_ref
            .as_ref()
            .ok_or_else(|| anyhow!("Artifact has no objectRef"))?;
        preflight_code_mount_size(cp, &object_ref.key, max_bytes).await?;
        let object = cp
            .objects
            .get(&object_ref.key)
            .await?
            .ok_or_else(|| anyhow!("Artifact object not found"))?;
        Ok((object.bytes, artifact.media_type, "artifact"))
    } else {
        Err(anyhow!("mount uri must start with file:// or artifact://"))
    }
}

async fn preflight_code_mount_size(
    cp: &ControlPlane,
    object_key: &str,
    max_bytes: u64,
) -> Result<()> {
    let metadata = cp
        .objects
        .head(object_key)
        .await?
        .ok_or_else(|| anyhow!("mounted object '{}' not found", object_key))?;
    if metadata.size_bytes > max_bytes {
        return Err(anyhow!(
            "mounted object '{}' is {} bytes, exceeding remaining {} byte input budget",
            object_key,
            metadata.size_bytes,
            max_bytes
        ));
    }
    Ok(())
}

fn validate_code_mount_path(value: &str) -> Result<PathBuf> {
    let trimmed = value.trim();
    if trimmed.is_empty() {
        return Err(anyhow!("mount_path must not be empty"));
    }
    let path = Path::new(trimmed);
    if path.is_absolute() {
        return Err(anyhow!("mount_path must be relative to {CODE_INPUT_MOUNT}"));
    }
    let mut clean = PathBuf::new();
    for component in path.components() {
        match component {
            Component::Normal(part) => clean.push(part),
            Component::CurDir => {}
            _ => return Err(anyhow!("mount_path must not contain '..' or prefixes")),
        }
    }
    if clean.as_os_str().is_empty() {
        return Err(anyhow!("mount_path must include a file name"));
    }
    Ok(clean)
}

fn default_code_mount_path(uri: &str, index: usize) -> PathBuf {
    let tail = uri
        .rsplit('/')
        .next()
        .map(safe_code_path_segment)
        .filter(|value| !value.is_empty() && value != "." && value != "..")
        .unwrap_or_else(|| format!("mount-{index}"));
    PathBuf::from(tail)
}

fn safe_code_path_segment(value: &str) -> String {
    value
        .chars()
        .map(|ch| {
            if ch.is_ascii_alphanumeric() || matches!(ch, '.' | '-' | '_') {
                ch
            } else {
                '_'
            }
        })
        .collect::<String>()
        .trim_matches('_')
        .to_string()
}

async fn read_file_bytes(cp: &ControlPlane, file: &resources_proto::File) -> Result<Vec<u8>> {
    let object_ref = file
        .status
        .as_ref()
        .and_then(|status| status.object_ref.as_ref())
        .ok_or_else(|| anyhow!("File has no objectRef"))?;
    let object = talon::control::cas::CasStore::new(cp.objects.clone())
        .get_object_decoded(&object_ref.key)
        .await?
        .ok_or_else(|| anyhow!("File object '{}' not found", object_ref.key))?;
    Ok(object.bytes)
}

async fn persist_code_outputs(
    cp: &ControlPlane,
    current_namespace: &str,
    current_agent: &str,
    current_session: &str,
    output_dir: &Path,
) -> Result<Vec<Value>> {
    let mut paths = Vec::new();
    collect_code_output_files(output_dir, output_dir, &mut paths)?;
    if paths.len() > MAX_CODE_OUTPUT_FILES {
        return Err(anyhow!(
            "code output contains {} files, exceeding limit of {}",
            paths.len(),
            MAX_CODE_OUTPUT_FILES
        ));
    }
    let mut total_bytes = 0_u64;
    let mut outputs = Vec::new();
    for relative in paths {
        let path = output_dir.join(&relative);
        let remaining_bytes = MAX_CODE_OUTPUT_BYTES
            .checked_sub(total_bytes)
            .ok_or_else(|| anyhow!("output byte count overflowed"))?;
        let bytes = read_code_output_bytes(&path, remaining_bytes)?;
        total_bytes = total_bytes
            .checked_add(bytes.len() as u64)
            .ok_or_else(|| anyhow!("output byte count overflowed"))?;
        if total_bytes > MAX_CODE_OUTPUT_BYTES {
            return Err(anyhow!(
                "code outputs exceed {} byte limit",
                MAX_CODE_OUTPUT_BYTES
            ));
        }
        let relative_virtual_path = code_relative_virtual_path(&relative);
        let output_mount_path = format!("{CODE_OUTPUT_MOUNT}/{relative_virtual_path}");
        let title = relative_virtual_path.clone();
        let media_type = mime_guess::from_path(&path)
            .first_or_octet_stream()
            .essence_str()
            .to_string();
        let artifact_output = create_artifact(
            cp,
            current_namespace,
            current_agent,
            current_session,
            &json!({
                "title": title,
                "media_type": media_type,
                "content_base64": general_purpose::STANDARD.encode(&bytes),
                "metadata": {
                    "source": "run_python_code",
                    "mountPath": output_mount_path.clone()
                }
            }),
        )
        .await?;
        let artifact_value: Value = serde_json::from_str(&artifact_output)?;
        outputs.push(json!({
            "path": output_mount_path,
            "sizeBytes": bytes.len(),
            "mediaType": media_type,
            "artifactUri": artifact_value.get("artifactUri").cloned().unwrap_or(Value::Null),
            "artifact": artifact_value.get("artifact").cloned().unwrap_or(Value::Null),
        }));
    }
    Ok(outputs)
}

fn read_code_output_bytes(path: &Path, remaining_bytes: u64) -> Result<Vec<u8>> {
    let metadata = fs::metadata(path)?;
    if !metadata.is_file() {
        return Err(anyhow!(
            "code output '{}' is not a regular file",
            path.display()
        ));
    }
    if metadata.len() > remaining_bytes {
        return Err(anyhow!(
            "code outputs exceed {} byte limit",
            MAX_CODE_OUTPUT_BYTES
        ));
    }

    let file = fs::File::open(path)?;
    let read_limit = remaining_bytes.saturating_add(1);
    let capacity = metadata.len().min(read_limit) as usize;
    let mut bytes = Vec::with_capacity(capacity);
    file.take(read_limit).read_to_end(&mut bytes)?;
    if bytes.len() as u64 > remaining_bytes {
        return Err(anyhow!(
            "code outputs exceed {} byte limit",
            MAX_CODE_OUTPUT_BYTES
        ));
    }
    Ok(bytes)
}

fn code_output_stats(output_dir: &Path) -> Result<(u64, usize)> {
    enforce_code_output_entry_limit(output_dir)?;
    let mut paths = Vec::new();
    collect_code_output_files(output_dir, output_dir, &mut paths)?;
    if paths.len() > MAX_CODE_OUTPUT_FILES {
        return Err(anyhow!(
            "code output contains {} files, exceeding limit of {}",
            paths.len(),
            MAX_CODE_OUTPUT_FILES
        ));
    }
    let mut total_bytes = 0_u64;
    for relative in &paths {
        let size = fs::metadata(output_dir.join(relative))?.len();
        total_bytes = total_bytes
            .checked_add(size)
            .ok_or_else(|| anyhow!("output byte count overflowed"))?;
        if total_bytes > MAX_CODE_OUTPUT_BYTES {
            return Err(anyhow!(
                "code outputs exceed {} byte limit",
                MAX_CODE_OUTPUT_BYTES
            ));
        }
    }
    Ok((total_bytes, paths.len()))
}

fn code_virtual_mount_path(root: &str, relative: &Path) -> String {
    format!("{root}/{}", code_relative_virtual_path(relative))
}

fn code_relative_virtual_path(relative: &Path) -> String {
    relative.to_string_lossy().replace('\\', "/")
}

fn collect_code_output_files(root: &Path, dir: &Path, paths: &mut Vec<PathBuf>) -> Result<()> {
    for entry in fs::read_dir(dir)? {
        let entry = entry?;
        let file_type = entry.file_type()?;
        let path = entry.path();
        if file_type.is_dir() {
            collect_code_output_files(root, &path, paths)?;
        } else if file_type.is_file() {
            let relative = path.strip_prefix(root)?.to_path_buf();
            paths.push(relative);
        }
    }
    paths.sort();
    Ok(())
}

fn count_code_output_entries(dir: &Path) -> Result<usize> {
    let mut count = 0;
    for entry in fs::read_dir(dir)? {
        let entry = entry?;
        count += 1;
        if count > MAX_CODE_OUTPUT_ENTRIES {
            return Ok(count);
        }
        if entry.file_type()?.is_dir() {
            count += count_code_output_entries(&entry.path())?;
            if count > MAX_CODE_OUTPUT_ENTRIES {
                return Ok(count);
            }
        }
    }
    Ok(count)
}

fn enforce_code_output_entry_limit(output_dir: &Path) -> Result<()> {
    let entries = count_code_output_entries(output_dir)?;
    if entries > MAX_CODE_OUTPUT_ENTRIES {
        return Err(anyhow!(
            "code output contains {} files or directories, exceeding limit of {} entries",
            entries,
            MAX_CODE_OUTPUT_ENTRIES
        ));
    }
    Ok(())
}

async fn call_talon_tool(
    config: &Config,
    cp: &ControlPlane,
    current_namespace: &str,
    current_agent: &str,
    current_session: &str,
    spec: &manifests::AgentSpec,
    context: &CodeRunContext,
    function_name: &str,
    args: monty_types::CallArgs,
    method_call: bool,
) -> Result<monty_types::MontyObject> {
    if function_name != TALON_TOOL_FUNCTION || method_call {
        return Err(anyhow!(
            "host function '{}' is not available; use {}(name, args={{}})",
            function_name,
            TALON_TOOL_FUNCTION
        ));
    }
    if args.kwargs().len() != 0 {
        return Err(anyhow!(
            "{TALON_TOOL_FUNCTION} does not accept keyword arguments"
        ));
    }
    let tool_name = args
        .arg(0)
        .ok_or_else(|| anyhow!("{TALON_TOOL_FUNCTION} requires a tool name"))?;
    let tool_name = tool_name
        .as_str()
        .ok_or_else(|| anyhow!("{TALON_TOOL_FUNCTION} first argument must be a string tool name"))?
        .to_string();
    if tool_name == RUN_PYTHON_CODE_TOOL {
        return Err(anyhow!("run_python_code cannot be called from code"));
    }
    context.reserve_tool_call()?;
    let tool_args = match args.arg(1) {
        Some(value) => monty_object_to_json(value)?,
        None => json!({}),
    };
    if !tool_args.is_object() {
        return Err(anyhow!(
            "{TALON_TOOL_FUNCTION} second argument must be a dict/object"
        ));
    }
    let output = run_code_phase(
        context.deadline,
        "Talon tool bridge",
        Box::pin(execute_tool_for_session(
            cp,
            current_namespace,
            current_agent,
            current_session,
            spec,
            &tool_name,
            &tool_args,
            config,
        )),
    )
    .await
    .map_err(|error| {
        if error.downcast_ref::<CodeDeadlineExceeded>().is_some() {
            error
        } else {
            anyhow!("Talon tool bridge failed: {error}")
        }
    })?
    .ok_or_else(|| anyhow!("unknown Talon tool '{}'", tool_name))?;
    match serde_json::from_str::<Value>(&output) {
        Ok(value) => json_to_monty_object(&value),
        Err(_) => Ok(monty_types::MontyObject::string(output)),
    }
}

fn bounded_monty_display(value: &impl fmt::Display) -> Result<String> {
    let mut writer = BoundedDisplayWriter::new(MAX_CODE_RESULT_BYTES);
    if fmt::Write::write_fmt(&mut writer, format_args!("{value}")).is_err() {
        if writer.exceeded {
            return Err(anyhow!(
                "Monty result exceeds the {} byte result limit",
                MAX_CODE_RESULT_BYTES
            ));
        }
        return Err(anyhow!("failed to serialize Monty result"));
    }
    Ok(writer.output)
}

struct BoundedDisplayWriter {
    output: String,
    written: usize,
    limit: usize,
    exceeded: bool,
}

impl BoundedDisplayWriter {
    fn new(limit: usize) -> Self {
        Self {
            output: String::new(),
            written: 0,
            limit,
            exceeded: false,
        }
    }
}

impl fmt::Write for BoundedDisplayWriter {
    fn write_str(&mut self, value: &str) -> fmt::Result {
        let remaining = self.limit.saturating_sub(self.written);
        if value.len() > remaining {
            self.exceeded = true;
            return Err(fmt::Error);
        }
        self.output.push_str(value);
        self.written += value.len();
        Ok(())
    }
}

struct BoundedByteWriter {
    bytes: Vec<u8>,
    limit: usize,
    exceeded: bool,
}

impl BoundedByteWriter {
    fn new(limit: usize) -> Self {
        Self {
            bytes: Vec::with_capacity(limit.min(8 * 1024)),
            limit,
            exceeded: false,
        }
    }
}

impl Write for BoundedByteWriter {
    fn write(&mut self, bytes: &[u8]) -> io::Result<usize> {
        let Some(next) = self.bytes.len().checked_add(bytes.len()) else {
            self.exceeded = true;
            return Err(io::Error::new(
                io::ErrorKind::WriteZero,
                "Monty result size overflowed",
            ));
        };
        if next > self.limit {
            self.exceeded = true;
            return Err(io::Error::new(
                io::ErrorKind::WriteZero,
                "Monty result exceeds the configured size limit",
            ));
        }
        self.bytes.extend_from_slice(bytes);
        Ok(bytes.len())
    }

    fn flush(&mut self) -> io::Result<()> {
        Ok(())
    }
}

struct CodeInputSizeWriter {
    written: usize,
    limit: usize,
    exceeded: bool,
}

impl CodeInputSizeWriter {
    fn new(limit: usize) -> Self {
        Self {
            written: 0,
            limit,
            exceeded: false,
        }
    }
}

impl Write for CodeInputSizeWriter {
    fn write(&mut self, bytes: &[u8]) -> io::Result<usize> {
        let Some(next) = self.written.checked_add(bytes.len()) else {
            self.exceeded = true;
            return Err(io::Error::new(
                io::ErrorKind::WriteZero,
                "code input size overflowed",
            ));
        };
        if next > self.limit {
            self.exceeded = true;
            return Err(io::Error::new(
                io::ErrorKind::WriteZero,
                "code inputs exceed the inline request limit",
            ));
        }
        self.written = next;
        Ok(bytes.len())
    }

    fn flush(&mut self) -> io::Result<()> {
        Ok(())
    }
}

fn validate_code_inline_request(args: &Value, code: &str) -> Result<()> {
    if code.len() > MAX_CODE_INLINE_REQUEST_BYTES {
        return Err(anyhow!(
            "code exceeds the {} byte inline request limit",
            MAX_CODE_INLINE_REQUEST_BYTES
        ));
    }

    let Some(inputs) = args.get("inputs") else {
        return Ok(());
    };
    if !inputs.is_object() {
        return Err(anyhow!("inputs must be a JSON object"));
    }

    let mut nodes = 0;
    validate_code_input_tree(inputs, 0, &mut nodes)?;

    let remaining = MAX_CODE_INLINE_REQUEST_BYTES
        .saturating_sub(code.len())
        .saturating_sub(CODE_INLINE_REQUEST_JSON_OVERHEAD_BYTES);
    let mut writer = CodeInputSizeWriter::new(remaining);
    if let Err(error) = serde_json::to_writer(&mut writer, inputs) {
        if writer.exceeded {
            return Err(anyhow!(
                "code and inputs exceed the {} byte inline request limit",
                MAX_CODE_INLINE_REQUEST_BYTES
            ));
        }
        return Err(anyhow!("failed to serialize code inputs: {error}"));
    }
    Ok(())
}

fn validate_code_input_tree(value: &Value, depth: usize, nodes: &mut usize) -> Result<()> {
    if depth > MAX_CODE_INPUT_DEPTH {
        return Err(anyhow!(
            "inputs exceed the maximum nesting depth of {}",
            MAX_CODE_INPUT_DEPTH
        ));
    }
    *nodes = nodes
        .checked_add(1)
        .ok_or_else(|| anyhow!("input node count overflowed"))?;
    if *nodes > MAX_CODE_INPUT_NODES {
        return Err(anyhow!(
            "inputs exceed the maximum of {} values",
            MAX_CODE_INPUT_NODES
        ));
    }
    match value {
        Value::Array(values) => {
            for value in values {
                validate_code_input_tree(value, depth + 1, nodes)?;
            }
        }
        Value::Object(values) => {
            for value in values.values() {
                validate_code_input_tree(value, depth + 1, nodes)?;
            }
        }
        Value::Null | Value::Bool(_) | Value::Number(_) | Value::String(_) => {}
    }
    Ok(())
}

fn monty_inputs_from_args(args: &Value) -> Result<Vec<(String, monty_types::MontyObject)>> {
    let Some(inputs) = args.get("inputs") else {
        return Ok(Vec::new());
    };
    let object = inputs
        .as_object()
        .ok_or_else(|| anyhow!("inputs must be a JSON object"))?;
    object
        .iter()
        .map(|(name, value)| {
            if !is_python_identifier(name) {
                return Err(anyhow!(
                    "input name '{}' is not a valid Python identifier",
                    name
                ));
            }
            Ok((name.clone(), json_to_monty_object(value)?))
        })
        .collect()
}

fn json_to_monty_object(value: &Value) -> Result<monty_types::MontyObject> {
    Ok(match value {
        Value::Null => monty_types::MontyObject::none(),
        Value::Bool(value) => monty_types::MontyObject::bool(*value),
        Value::Number(number) => {
            if let Some(value) = number.as_i64() {
                monty_types::MontyObject::int(value)
            } else if let Some(value) = number.as_u64() {
                let value = i64::try_from(value)
                    .map_err(|_| anyhow!("integer input exceeds Monty's i64 boundary"))?;
                monty_types::MontyObject::int(value)
            } else {
                monty_types::MontyObject::float(
                    number
                        .as_f64()
                        .ok_or_else(|| anyhow!("invalid JSON number input"))?,
                )
            }
        }
        Value::String(value) => monty_types::MontyObject::string(value.clone()),
        Value::Array(values) => monty_types::MontyObject::list(
            values
                .iter()
                .map(json_to_monty_object)
                .collect::<Result<Vec<_>>>()?,
        ),
        Value::Object(object) => monty_types::MontyObject::dict(
            object
                .iter()
                .map(|(key, value)| {
                    Ok((
                        monty_types::MontyObject::string(key.clone()),
                        json_to_monty_object(value)?,
                    ))
                })
                .collect::<Result<Vec<_>>>()?,
        ),
    })
}

fn is_python_identifier(value: &str) -> bool {
    let mut chars = value.chars();
    let Some(first) = chars.next() else {
        return false;
    };
    (first == '_' || first.is_ascii_alphabetic())
        && chars.all(|ch| ch == '_' || ch.is_ascii_alphanumeric())
}

#[cfg(test)]
mod tests {
    #[allow(unused_imports)]
    use crate::talon;

    use super::*;
    use crate::test_support::EmptyPubSub;
    use crate::test_support::MockKvStore;
    use std::collections::HashMap;
    use std::sync::Arc;
    use talon::control::config::CapabilityGate;
    use talon::control::object_store::InMemoryObjectStore;
    use talon::control::object_store::ObjectMetadata;
    use talon::control::object_store::ObjectStore;
    use talon::control::scheduler::ScheduleWakeupRequest;
    use talon::control::scheduler::ScheduledWakeup;
    use talon::control::scheduler::SchedulerBackend;
    use tokio::sync::Mutex;

    // These integration cases share the process-wide code-execution limiter.
    // Start each case's deadline only after the preceding case has released it.
    static MONTY_TEST_LOCK: Mutex<()> = Mutex::const_new(());

    #[derive(Default)]
    struct MockScheduler {
        scheduled: Mutex<Vec<ScheduleWakeupRequest>>,
        cancelled: Mutex<Vec<String>>,
    }

    #[async_trait::async_trait]
    impl SchedulerBackend for MockScheduler {
        async fn schedule(&self, req: ScheduleWakeupRequest) -> anyhow::Result<ScheduledWakeup> {
            self.scheduled.lock().await.push(req);
            Ok(ScheduledWakeup {
                handle: Some("handle-1".to_string()),
                armed: true,
            })
        }

        async fn cancel(&self, handle: &str) -> anyhow::Result<()> {
            self.cancelled.lock().await.push(handle.to_string());
            Ok(())
        }
    }

    fn control_plane(kv: Arc<MockKvStore>, scheduler: Arc<MockScheduler>) -> ControlPlane {
        ControlPlane::builder(kv, Arc::new(EmptyPubSub))
            .scheduler(scheduler)
            .build()
    }

    fn code_spec(capabilities: &[&str]) -> manifests::AgentSpec {
        manifests::AgentSpec {
            capabilities: HashMap::from([(
                "code".to_string(),
                talon::protocol::protobuf_value::ListValue {
                    values: capabilities
                        .iter()
                        .map(|action| talon::protocol::protobuf_value::Value {
                            kind: Some(ProtoValueKind::StringValue((*action).to_string())),
                        })
                        .collect(),
                },
            )]),
            ..manifests::AgentSpec::default()
        }
    }

    fn code_and_file_spec(
        code_capabilities: &[&str],
        file_capabilities: &[&str],
    ) -> manifests::AgentSpec {
        manifests::AgentSpec {
            capabilities: HashMap::from([
                (
                    "code".to_string(),
                    talon::protocol::protobuf_value::ListValue {
                        values: code_capabilities
                            .iter()
                            .map(|action| talon::protocol::protobuf_value::Value {
                                kind: Some(ProtoValueKind::StringValue((*action).to_string())),
                            })
                            .collect(),
                    },
                ),
                (
                    "files".to_string(),
                    talon::protocol::protobuf_value::ListValue {
                        values: file_capabilities
                            .iter()
                            .map(|action| talon::protocol::protobuf_value::Value {
                                kind: Some(ProtoValueKind::StringValue((*action).to_string())),
                            })
                            .collect(),
                    },
                ),
            ]),
            ..manifests::AgentSpec::default()
        }
    }

    #[test]
    fn code_execution_config_uses_serverless_defaults_and_ignores_invalid_values() {
        let config = CodeExecutionConfig::from_getter(|name| match name {
            "TALON_CODE_MAX_CONCURRENT_RUNS" => Some("0".to_string()),
            "TALON_CODE_MEMORY_BUDGET_BYTES" => Some("invalid".to_string()),
            "TALON_CODE_QUEUE_TIMEOUT_MS" => Some("0".to_string()),
            "TALON_CODE_MAX_QUEUED_RUNS" => Some("3".to_string()),
            "TALON_CODE_MAX_TOOL_CALLS" => Some("2".to_string()),
            _ => None,
        });
        assert_eq!(config.max_concurrent_runs, 1);
        assert_eq!(config.memory_budget_bytes, DEFAULT_CODE_MEMORY_BUDGET_BYTES);
        assert_eq!(config.queue_timeout, Duration::from_secs(30));
        assert_eq!(config.max_queued_runs, 3);
        assert_eq!(config.max_tool_calls, 2);
    }

    #[test]
    fn code_inline_request_rejects_oversized_code_before_conversion() {
        let code = "x".repeat(MAX_CODE_INLINE_REQUEST_BYTES + 1);
        let error = validate_code_inline_request(&json!({ "inputs": {} }), &code)
            .unwrap_err()
            .to_string();
        assert!(error.contains("inline request limit"), "{error}");
    }

    #[test]
    fn code_inline_request_rejects_oversized_inputs_before_conversion() {
        let inputs = json!({
            "payload": "x".repeat(MAX_CODE_INLINE_REQUEST_BYTES)
        });
        let error = validate_code_inline_request(&json!({ "inputs": inputs }), "1")
            .unwrap_err()
            .to_string();
        assert!(error.contains("inline request limit"), "{error}");
    }

    #[test]
    fn code_inline_request_rejects_deep_inputs() {
        let mut inputs = Value::Null;
        for _ in 0..=MAX_CODE_INPUT_DEPTH {
            inputs = json!({ "nested": inputs });
        }
        let error = validate_code_inline_request(&json!({ "inputs": inputs }), "1")
            .unwrap_err()
            .to_string();
        assert!(error.contains("nesting depth"), "{error}");
    }

    #[test]
    fn code_inline_request_rejects_excessive_input_nodes() {
        let inputs = Value::Object(
            (0..=MAX_CODE_INPUT_NODES)
                .map(|index| (format!("value-{index}"), Value::Null))
                .collect(),
        );
        let error = validate_code_inline_request(&json!({ "inputs": inputs }), "1")
            .unwrap_err()
            .to_string();
        assert!(error.contains("values"), "{error}");
    }

    #[tokio::test]
    async fn code_execution_limiter_bounds_queue_and_releases_reservations() {
        let limiter = CodeExecutionLimiter::new(CodeExecutionConfig {
            max_concurrent_runs: 1,
            memory_budget_bytes: code_memory_reservation_bytes(1).unwrap(),
            queue_timeout: Duration::from_millis(10),
            max_queued_runs: 0,
            max_tool_calls: 1,
        });
        let reservation = limiter.acquire(1).await.unwrap();
        let error = match limiter.acquire(1).await {
            Ok(_) => panic!("second code execution should not be admitted"),
            Err(error) => error.to_string(),
        };
        assert!(error.contains("worker queue is full"), "{error}");
        drop(reservation);
        assert!(limiter.acquire(1).await.is_ok());
    }

    #[tokio::test]
    async fn cancelled_limiter_waits_release_queue_occupancy() {
        let reservation_bytes = code_memory_reservation_bytes(1).unwrap();
        let limiter = CodeExecutionLimiter::new(CodeExecutionConfig {
            max_concurrent_runs: 1,
            memory_budget_bytes: reservation_bytes,
            queue_timeout: Duration::from_secs(30),
            max_queued_runs: 1,
            max_tool_calls: 1,
        });
        let reservation = limiter.acquire(1).await.unwrap();
        assert!(
            tokio::time::timeout(Duration::from_millis(1), limiter.acquire(1))
                .await
                .is_err()
        );
        assert_eq!(limiter.queued_or_active.load(Ordering::Acquire), 1);
        drop(reservation);
        assert_eq!(limiter.queued_or_active.load(Ordering::Acquire), 0);
        assert!(limiter.acquire(1).await.is_ok());
    }

    #[tokio::test]
    async fn cancelled_memory_wait_releases_queue_occupancy() {
        let reservation_bytes = code_memory_reservation_bytes(1).unwrap();
        let limiter = CodeExecutionLimiter::new(CodeExecutionConfig {
            max_concurrent_runs: 2,
            memory_budget_bytes: reservation_bytes,
            queue_timeout: Duration::from_secs(30),
            max_queued_runs: 1,
            max_tool_calls: 1,
        });
        let reservation = limiter.acquire(1).await.unwrap();
        assert!(
            tokio::time::timeout(Duration::from_millis(1), limiter.acquire(1))
                .await
                .is_err()
        );
        assert_eq!(limiter.queued_or_active.load(Ordering::Acquire), 1);
        drop(reservation);
        assert_eq!(limiter.queued_or_active.load(Ordering::Acquire), 0);
        assert!(limiter.acquire(1).await.is_ok());
    }

    #[tokio::test]
    async fn internal_queue_timeout_releases_occupancy_once() {
        let reservation_bytes = code_memory_reservation_bytes(1).unwrap();
        let limiter = CodeExecutionLimiter::new(CodeExecutionConfig {
            max_concurrent_runs: 1,
            memory_budget_bytes: reservation_bytes,
            queue_timeout: Duration::from_millis(1),
            max_queued_runs: 1,
            max_tool_calls: 1,
        });
        let reservation = limiter.acquire(1).await.unwrap();
        let error = match limiter.acquire(1).await {
            Ok(_) => panic!("second code execution should time out"),
            Err(error) => error.to_string(),
        };
        assert!(error.contains("worker slot"), "{error}");
        assert_eq!(limiter.queued_or_active.load(Ordering::Acquire), 1);
        drop(reservation);
        assert_eq!(limiter.queued_or_active.load(Ordering::Acquire), 0);
        assert!(limiter.acquire(1).await.is_ok());
    }

    #[test]
    fn code_output_capture_is_bounded_per_stream() {
        let mut capture = CodeOutputCapture::new();
        capture.push(
            monty_types::PrintStream::Stdout,
            &"x".repeat(MAX_CODE_STDOUT_BYTES + 32),
        );
        capture.push(
            monty_types::PrintStream::Stderr,
            &"y".repeat(MAX_CODE_STDERR_BYTES + 32),
        );
        assert!(capture.truncated());
        let (stdout, stderr) = capture.finish();
        assert!(stdout.len() <= MAX_CODE_STDOUT_BYTES + 64);
        assert!(stderr.len() <= MAX_CODE_STDERR_BYTES + 64);
        assert!(stdout.contains("stdout truncated"));
        assert!(stderr.contains("stderr truncated"));
    }

    #[test]
    fn code_output_entry_limit_rejects_excessive_directories() {
        let temp_dir = tempfile::tempdir().unwrap();
        for index in 0..=MAX_CODE_OUTPUT_ENTRIES {
            fs::create_dir(temp_dir.path().join(format!("entry-{index}"))).unwrap();
        }
        let error = enforce_code_output_entry_limit(temp_dir.path())
            .unwrap_err()
            .to_string();
        assert!(error.contains("exceeding limit"), "{error}");
    }

    #[test]
    fn code_memory_reservation_covers_runtime_and_mount_bounds() {
        assert_eq!(
            code_memory_reservation_bytes(128 * 1024 * 1024).unwrap(),
            246 * 1024 * 1024
        );
    }
    #[test]
    fn register_code_tools_respects_capabilities() {
        let mut registry = ToolRegistry::new();
        register_tools(&mut registry, &code_spec(&["run"]), &Config::default());
        assert!(registry.get_tool(RUN_PYTHON_CODE_TOOL).is_some());

        let mut empty_registry = ToolRegistry::new();
        register_tools(&mut empty_registry, &code_spec(&[]), &Config::default());
        assert!(empty_registry.get_tool(RUN_PYTHON_CODE_TOOL).is_none());
    }

    #[test]
    fn code_tool_schema_is_openai_compatible() {
        let mut registry = ToolRegistry::new();
        register(&mut registry, &code_spec(&["run"]), &Config::default());
        let tool = registry
            .get_tool(RUN_PYTHON_CODE_TOOL)
            .expect("run_python_code should be registered");
        assert_eq!(tool.input_schema["type"], "object");
        for keyword in ["anyOf", "oneOf", "allOf", "not"] {
            assert!(
                tool.input_schema.get(keyword).is_none(),
                "top-level {keyword} is not OpenAI-compatible"
            );
        }
    }

    #[tokio::test]
    async fn run_python_code_executes_with_monty() {
        if !monty_runtime_available_for_test() {
            return;
        }
        let _guard = MONTY_TEST_LOCK.lock().await;
        let kv = Arc::new(MockKvStore::default());
        let scheduler = Arc::new(MockScheduler::default());
        let cp = control_plane(kv, scheduler);
        let output = execute_tool_for_session(
            &cp,
            "Tenant:test:Workspace:main",
            "analyst",
            "session-1",
            &code_spec(&["run"]),
            RUN_PYTHON_CODE_TOOL,
            &json!({
                "code": "print('checking')\nsum(values) + offset",
                "inputs": {
                    "values": [1, 2, 3],
                    "offset": 4
                },
                "timeout_ms": 5000,
                "memory_bytes": 1048576
            }),
            &Config::default(),
        )
        .await
        .unwrap()
        .unwrap();
        let value: Value = serde_json::from_str(&output).unwrap();
        assert_eq!(value["ok"], true);
        assert_eq!(value["runtime"], "monty");
        assert_eq!(value["stdout"], "checking\n");
        assert_eq!(value["result"], "10");
    }

    #[tokio::test]
    async fn run_python_code_cannot_access_unmounted_host_apis() {
        if !monty_runtime_available_for_test() {
            return;
        }
        let _guard = MONTY_TEST_LOCK.lock().await;
        let directory = tempfile::tempdir().unwrap();
        let private_file = directory.path().join("unmounted.txt");
        fs::write(&private_file, "host-only fixture").unwrap();
        let path_literal = serde_json::to_string(private_file.to_str().unwrap()).unwrap();
        let snippets = [
            format!("from pathlib import Path\nPath({path_literal}).read_text()"),
            "import os\nos.getenv('HOME')".to_string(),
            "import socket\nsocket.socket()".to_string(),
        ];
        let cp = control_plane(
            Arc::new(MockKvStore::default()),
            Arc::new(MockScheduler::default()),
        );
        let spec = code_and_file_spec(&["run"], &["read", "create"]);
        for (index, snippet) in snippets.iter().enumerate() {
            let marker_path = format!("/host-boundary-{index}.txt");
            let code = format!("talon_tool('create_file', {{'path': '{marker_path}', 'content': 'started'}})\n{snippet}");
            let result = execute_tool_for_session(
                &cp,
                "Tenant:test:Workspace:main",
                "analyst",
                "session-1",
                &spec,
                RUN_PYTHON_CODE_TOOL,
                &json!({"code": code, "timeout_ms": 5000}),
                &Config::default(),
            )
            .await;
            assert!(result.is_err(), "an unmounted host API was allowed");
            // A startup failure must not count as proof of sandbox enforcement.
            let marker = execute_tool_for_session(
                &cp,
                "Tenant:test:Workspace:main",
                "analyst",
                "session-1",
                &spec,
                READ_FILE_TOOL,
                &json!({"path": marker_path}),
                &Config::default(),
            )
            .await
            .unwrap()
            .unwrap();
            assert_eq!(marker, "started");
        }
    }

    #[tokio::test]
    async fn run_python_code_enforces_hard_wall_deadline() {
        if !monty_runtime_available_for_test() {
            return;
        }
        let _guard = MONTY_TEST_LOCK.lock().await;
        let kv = Arc::new(MockKvStore::default());
        let scheduler = Arc::new(MockScheduler::default());
        let cp = control_plane(kv, scheduler);
        let spec = code_and_file_spec(&["run"], &["read", "create"]);
        let started = Instant::now();
        execute_tool_for_session(
            &cp,
            "Tenant:test:Workspace:main",
            "analyst",
            "session-1",
            &spec,
            RUN_PYTHON_CODE_TOOL,
            &json!({
                "code": "talon_tool('create_file', {'path': '/deadline-started.txt', 'content': 'started'})\nwhile True: pass",
                "timeout_ms": 3000,
                "memory_bytes": 1048576,
                "persist_outputs": false
            }),
            &Config::default(),
        )
        .await
        .unwrap_err();
        assert!(started.elapsed() < Duration::from_secs(6));
        // Prove the snippet ran before timing out, rather than accepting a
        // spawn/checkout failure as evidence that an infinite loop was stopped.
        let marker = execute_tool_for_session(
            &cp,
            "Tenant:test:Workspace:main",
            "analyst",
            "session-1",
            &spec,
            READ_FILE_TOOL,
            &json!({"path": "/deadline-started.txt"}),
            &Config::default(),
        )
        .await
        .unwrap()
        .unwrap();
        assert_eq!(marker, "started");
    }

    #[tokio::test]
    async fn run_python_code_rejects_oversized_output_without_persistence() {
        if !monty_runtime_available_for_test() {
            return;
        }
        let _guard = MONTY_TEST_LOCK.lock().await;
        let kv = Arc::new(MockKvStore::default());
        let scheduler = Arc::new(MockScheduler::default());
        let cp = control_plane(kv, scheduler);
        let error = execute_tool_for_session(
            &cp,
            "Tenant:test:Workspace:main",
            "analyst",
            "session-1",
            &code_spec(&["run"]),
            RUN_PYTHON_CODE_TOOL,
            &json!({
                "code": "from pathlib import Path\nPath('/talon/output/too-large.bin').write_bytes(b'x' * (25 * 1024 * 1024 + 1))",
                "timeout_ms": 5000,
                "memory_bytes": 128 * 1024 * 1024,
                "persist_outputs": false
            }), &Config::default(),
        )
        .await
        .unwrap_err()
        .to_string();
        assert!(
            error.contains("output") || error.contains("write"),
            "{error}"
        );
    }

    #[tokio::test]
    async fn run_python_code_rejects_excessive_output_entries_during_execution() {
        if !monty_runtime_available_for_test() {
            return;
        }
        let _guard = MONTY_TEST_LOCK.lock().await;
        let kv = Arc::new(MockKvStore::default());
        let scheduler = Arc::new(MockScheduler::default());
        let cp = control_plane(kv, scheduler);
        let error = execute_tool_for_session(
            &cp,
            "Tenant:test:Workspace:main",
            "analyst",
            "session-1",
            &code_spec(&["run"]),
            RUN_PYTHON_CODE_TOOL,
            &json!({
                "code": "from pathlib import Path\nroot = Path('/talon/output')\nfor index in range(101):\n    (root / f'dir-{index}').mkdir()",
                "timeout_ms": 5000,
                "memory_bytes": 1048576,
                "persist_outputs": false
            }), &Config::default(),
        )
        .await
        .unwrap_err()
        .to_string();
        assert!(
            error.contains("exceeding limit") || error.contains("entries"),
            "{error}"
        );
    }

    #[tokio::test]
    async fn run_python_code_requires_capability() {
        let kv = Arc::new(MockKvStore::default());
        let scheduler = Arc::new(MockScheduler::default());
        let cp = control_plane(kv, scheduler);
        let err = execute_tool_for_session(
            &cp,
            "Tenant:test:Workspace:main",
            "analyst",
            "session-1",
            &code_spec(&[]),
            RUN_PYTHON_CODE_TOOL,
            &json!({ "code": "1 + 1" }),
            &Config::default(),
        )
        .await
        .unwrap_err()
        .to_string();
        assert!(err.contains("code:run"));
    }

    #[tokio::test]
    async fn run_python_code_respects_global_capability_gate() {
        let kv = Arc::new(MockKvStore::default());
        let scheduler = Arc::new(MockScheduler::default());
        let cp = control_plane(kv, scheduler);
        let mut config = Config::default();
        config.capabilities.insert(
            "code".to_string(),
            CapabilityGate {
                actions: HashMap::from([(String::from("run"), false)]),
            },
        );
        let err = execute(
            &config,
            &cp,
            "Tenant:test:Workspace:main",
            "analyst",
            "session-1",
            &code_spec(&["run"]),
            RUN_PYTHON_CODE_TOOL,
            &json!({ "code": "1 + 1" }),
        )
        .await
        .unwrap_err()
        .to_string();
        assert!(
            err.contains("disabled by deployment configuration"),
            "{err}"
        );
    }

    #[tokio::test]
    async fn run_python_code_mounts_files_and_persists_outputs() {
        if !monty_runtime_available_for_test() {
            return;
        }
        let _guard = MONTY_TEST_LOCK.lock().await;
        let kv = Arc::new(MockKvStore::default());
        let scheduler = Arc::new(MockScheduler::default());
        let cp = control_plane(kv, scheduler);
        let namespace = "Tenant:test:Workspace:main";
        let spec = code_and_file_spec(&["run"], &["read", "create"]);
        execute_tool_for_session(
            &cp,
            namespace,
            "analyst",
            "session-1",
            &spec,
            CREATE_FILE_TOOL,
            &json!({
                "path": "/datasets/input.txt",
                "content": "hello mount",
                "media_type": "text/plain"
            }),
            &Config::default(),
        )
        .await
        .unwrap()
        .unwrap();

        let output = execute_tool_for_session(
            &cp,
            namespace,
            "analyst",
            "session-1",
            &spec,
            RUN_PYTHON_CODE_TOOL,
            &json!({
                "code": "from pathlib import Path\ntext = Path('/talon/input/input.txt').read_text()\nPath('/talon/output/summary.txt').write_text(text.upper())\ntext",
                "mounts": [
                    {
                        "uri": file_uri(namespace, "/datasets/input.txt"),
                        "mount_path": "input.txt"
                    }
                ],
                "timeout_ms": 5000
            }), &Config::default(),
        )
        .await
        .unwrap()
        .unwrap();
        let value: Value = serde_json::from_str(&output).unwrap();
        assert_eq!(value["value"], json!({"String": "hello mount"}));
        assert_eq!(
            value["mountedInputs"][0]["mountPath"],
            "/talon/input/input.txt"
        );
        let artifact_uri = value["outputs"][0]["artifactUri"].as_str().unwrap();
        let read = execute_tool_for_session(
            &cp,
            namespace,
            "analyst",
            "session-1",
            &spec,
            READ_ARTIFACT_TOOL,
            &json!({ "artifact_uri": artifact_uri }),
            &Config::default(),
        )
        .await
        .unwrap()
        .unwrap();
        assert_eq!(read, "HELLO MOUNT");
    }

    #[tokio::test]
    async fn run_python_code_rejects_duplicate_mount_paths_before_runtime() {
        let kv = Arc::new(MockKvStore::default());
        let scheduler = Arc::new(MockScheduler::default());
        let cp = control_plane(kv, scheduler);
        let namespace = "Tenant:test:Workspace:main";
        let spec = code_and_file_spec(&["run"], &["read", "create"]);
        execute_tool_for_session(
            &cp,
            namespace,
            "analyst",
            "session-1",
            &spec,
            CREATE_FILE_TOOL,
            &json!({
                "path": "/datasets/one.txt",
                "content": "one",
                "media_type": "text/plain"
            }),
            &Config::default(),
        )
        .await
        .unwrap()
        .unwrap();
        let error = execute_tool_for_session(
            &cp,
            namespace,
            "analyst",
            "session-1",
            &spec,
            RUN_PYTHON_CODE_TOOL,
            &json!({
                "code": "1",
                "mounts": [
                    {
                        "uri": file_uri(namespace, "/datasets/one.txt"),
                        "mount_path": "input.txt"
                    },
                    {
                        "uri": file_uri(namespace, "/datasets/two.txt"),
                        "mount_path": "input.txt"
                    }
                ]
            }),
            &Config::default(),
        )
        .await
        .unwrap_err()
        .to_string();
        assert!(
            error.contains("mount_path 'input.txt' is used more than once"),
            "{error}"
        );
    }

    #[test]
    fn default_code_mount_paths_do_not_use_dot_segments() {
        assert_eq!(
            default_code_mount_path("file://Tenant:test:Workspace:main/..", 7),
            PathBuf::from("mount-7")
        );
        assert_eq!(
            default_code_mount_path("file://Tenant:test:Workspace:main/.", 8),
            PathBuf::from("mount-8")
        );
        assert_eq!(
            default_code_mount_path("file://Tenant:test:Workspace:main/data.txt", 9),
            PathBuf::from("data.txt")
        );
    }

    #[test]
    fn code_virtual_mount_paths_use_forward_slashes() {
        let path = PathBuf::from("nested\\windows-name.txt");
        assert_eq!(
            code_virtual_mount_path(CODE_OUTPUT_MOUNT, &path),
            "/talon/output/nested/windows-name.txt"
        );
    }

    #[test]
    fn monty_object_to_json_rejects_non_finite_floats() {
        let error = monty_object_to_json(monty_types::MontyObject::float(f64::NAN).as_ref())
            .unwrap_err()
            .to_string();
        assert!(
            error.contains("non-finite float not supported in talon_tool args"),
            "{error}"
        );
        assert!(
            monty_object_to_json(monty_types::MontyObject::float(f64::INFINITY).as_ref()).is_err()
        );
    }

    #[tokio::test]
    async fn code_phase_timeout_uses_absolute_deadline() {
        for phase in [
            "Monty mount preparation",
            "Monty checkout",
            "Monty execution",
            "Talon tool bridge",
            "Monty output persistence",
        ] {
            let deadline = Instant::now() + Duration::from_millis(10);
            let error = run_code_phase(deadline, phase, async {
                tokio::time::sleep(Duration::from_millis(50)).await;
                Ok::<_, anyhow::Error>(())
            })
            .await
            .unwrap_err()
            .to_string();
            assert!(error.contains("timed out"), "{error}");
        }
    }

    #[test]
    fn monty_result_serialization_is_bounded() {
        let small = monty_types::MontyObject::string("ok".to_string());
        assert_eq!(bounded_monty_display(&small).unwrap(), "ok");
        assert!(bounded_monty_json(&small).is_ok());

        let near_limit = monty_types::MontyObject::string("x".repeat(MAX_CODE_RESULT_BYTES - 32));
        assert!(bounded_monty_display(&near_limit).is_ok());
        assert!(bounded_monty_json(&near_limit).is_ok());

        let large = monty_types::MontyObject::string("x".repeat(MAX_CODE_RESULT_BYTES + 1));
        assert!(bounded_monty_display(&large)
            .unwrap_err()
            .to_string()
            .contains("result limit"));
        assert!(bounded_monty_json(&large).is_err());
    }

    #[test]
    fn monty_object_to_json_rejects_excessive_nesting() {
        let mut value = monty_types::MontyObject::int(1);
        for _ in 0..=MAX_CODE_INPUT_DEPTH {
            value = monty_types::MontyObject::list(vec![value]);
        }
        assert!(monty_object_to_json(value.as_ref()).is_err());
        assert!(bounded_monty_json(&value).is_err());
    }

    #[test]
    fn file_read_namespace_scope_allows_ancestors_only() {
        let current = "Tenant:team:Workspace:main";
        for allowed in [current, "Tenant:team:Workspace", "Tenant:team", "Tenant"] {
            ensure_file_read_namespace(current, allowed).unwrap();
        }
        for denied in [
            "current",
            "Tenant:team:Workspace:other",
            "Tenant:other",
            "Tenant:team:Workspace:main:child",
        ] {
            let error = ensure_file_read_namespace(current, denied)
                .unwrap_err()
                .to_string();
            assert!(
                error.contains("outside the current namespace ancestry"),
                "{error}"
            );
        }
    }

    #[tokio::test]
    async fn code_file_mount_enforces_deployment_read_gate_before_lookup() {
        let cp = control_plane(
            Arc::new(MockKvStore::default()),
            Arc::new(MockScheduler::default()),
        );
        let mut spec = code_and_file_spec(&["run"], &["read"]);
        let grant = code_and_file_spec(&[], &["Tenant:other"])
            .capabilities
            .remove("files")
            .unwrap();
        spec.capabilities.insert("fileNamespaces".into(), grant);
        let mut config = Config::default();
        config.capabilities.insert(
            "files".into(),
            CapabilityGate {
                actions: HashMap::from([("read".into(), false)]),
            },
        );
        for uri in ["file://Tenant:own/data.txt", "file://Tenant:other/data.txt"] {
            let error = read_code_mount_source(
                &config,
                &cp,
                "Tenant:own",
                "agent",
                "session",
                &spec,
                uri,
                MAX_CODE_INPUT_BYTES,
            )
            .await
            .unwrap_err();
            assert_eq!(
                error.to_string(),
                "capability 'files:read' is disabled by deployment configuration"
            );
        }
    }

    #[tokio::test]
    async fn code_file_mount_honors_exact_grant_and_current_alias() {
        let cp = control_plane(
            Arc::new(MockKvStore::default()),
            Arc::new(MockScheduler::default()),
        );
        for ns in ["Tenant:own", "Tenant:other"] {
            files::create_file_tool(&cp, ns, &json!({"path":"/data.txt", "content":ns}))
                .await
                .unwrap();
        }
        let mut spec = code_and_file_spec(&["run"], &["read"]);
        let grant = code_and_file_spec(&[], &["Tenant:other"])
            .capabilities
            .remove("files")
            .unwrap();
        spec.capabilities.insert("fileNamespaces".into(), grant);
        for (uri, expected) in [
            ("file://Tenant:other/data.txt", "Tenant:other"),
            ("file://current/data.txt", "Tenant:own"),
        ] {
            let (bytes, _, _) = read_code_mount_source(
                &Config::default(),
                &cp,
                "Tenant:own",
                "agent",
                "session",
                &spec,
                uri,
                MAX_CODE_INPUT_BYTES,
            )
            .await
            .unwrap();
            assert_eq!(bytes, expected.as_bytes());
        }
    }

    #[tokio::test]
    async fn code_file_mount_rejects_non_ancestral_namespace_before_lookup() {
        let cp = control_plane(
            Arc::new(MockKvStore::default()),
            Arc::new(MockScheduler::default()),
        );
        let error = read_code_mount_source(
            &Config::default(),
            &cp,
            "Tenant:team:Workspace:main",
            "analyst",
            "session-1",
            &code_and_file_spec(&["run"], &["read"]),
            "file://Tenant:other/datasets/secret.txt",
            MAX_CODE_INPUT_BYTES,
        )
        .await
        .unwrap_err()
        .to_string();
        assert!(error.contains("file namespace access denied"), "{error}");

        let error = execute_tool_for_session(
            &cp,
            "Tenant:team:Workspace:main",
            "analyst",
            "session-1",
            &code_and_file_spec(&["run"], &["read"]),
            READ_FILE_TOOL,
            &json!({ "uri": "file://Tenant:other/datasets/secret.txt" }),
            &Config::default(),
        )
        .await
        .unwrap_err()
        .to_string();
        assert!(error.contains("file namespace access denied"), "{error}");
    }

    #[tokio::test]
    async fn code_artifact_mounts_use_existing_artifact_access_grants() {
        let kv = Arc::new(MockKvStore::default());
        let scheduler = Arc::new(MockScheduler::default());
        let cp = control_plane(kv, scheduler);
        let namespace = "Tenant:test:Workspace:main";
        let writer = "writer";
        let writer_session = "session-1";
        let reader = "reader";
        let reader_session = "session-2";
        let artifact_output = execute_tool_for_session(
            &cp,
            namespace,
            writer,
            writer_session,
            &manifests::AgentSpec::default(),
            CREATE_ARTIFACT_TOOL,
            &json!({
                "title": "mountable.txt",
                "media_type": "text/plain",
                "content": "artifact contents"
            }),
            &Config::default(),
        )
        .await
        .unwrap()
        .unwrap();
        let artifact_output: Value = serde_json::from_str(&artifact_output).unwrap();
        let artifact_uri = artifact_output["artifactUri"].as_str().unwrap();
        let denied = read_code_mount_source(
            &Config::default(),
            &cp,
            namespace,
            reader,
            reader_session,
            &code_spec(&["run"]),
            artifact_uri,
            MAX_CODE_INPUT_BYTES,
        )
        .await
        .unwrap_err()
        .to_string();
        assert!(denied.contains("artifact access denied"), "{denied}");

        execute_tool_for_session(
            &cp,
            namespace,
            writer,
            writer_session,
            &manifests::AgentSpec::default(),
            GRANT_ARTIFACT_TOOL,
            &json!({
                "artifact_uri": artifact_uri,
                "target_agent": reader,
                "target_session_id": reader_session,
                "operations": ["read"]
            }),
            &Config::default(),
        )
        .await
        .unwrap()
        .unwrap();
        let (bytes, media_type, source_kind) = read_code_mount_source(
            &Config::default(),
            &cp,
            namespace,
            reader,
            reader_session,
            &code_spec(&["run"]),
            artifact_uri,
            MAX_CODE_INPUT_BYTES,
        )
        .await
        .unwrap();
        assert_eq!(bytes, b"artifact contents");
        assert_eq!(media_type, "text/plain");
        assert_eq!(source_kind, "artifact");
    }

    #[tokio::test]
    async fn code_mount_preflight_enforces_remaining_input_budget() {
        let store = Arc::new(InMemoryObjectStore::default());
        store
            .put(
                "mount-object",
                &[0_u8; 2],
                ObjectMetadata {
                    media_type: "application/octet-stream".to_string(),
                    ..Default::default()
                },
            )
            .await
            .unwrap();
        let cp = ControlPlane::builder(Arc::new(MockKvStore::default()), Arc::new(EmptyPubSub))
            .objects(store)
            .build();

        let error = preflight_code_mount_size(&cp, "mount-object", 1)
            .await
            .unwrap_err()
            .to_string();
        assert!(error.contains("remaining 1 byte input budget"), "{error}");
    }

    #[tokio::test]
    async fn persist_code_outputs_rejects_oversized_file_before_reading() {
        let temp_dir = tempfile::tempdir().unwrap();
        let output_path = temp_dir.path().join("oversized.bin");
        let file = fs::File::create(&output_path).unwrap();
        file.set_len(MAX_CODE_OUTPUT_BYTES + 1).unwrap();

        let cp = control_plane(
            Arc::new(MockKvStore::default()),
            Arc::new(MockScheduler::default()),
        );
        let error = persist_code_outputs(
            &cp,
            "Tenant:test:Workspace:main",
            "analyst",
            "session-1",
            temp_dir.path(),
        )
        .await
        .unwrap_err()
        .to_string();
        assert!(error.contains("code outputs exceed"), "{error}");
    }

    #[tokio::test]
    async fn run_python_code_can_call_talon_tools_but_not_itself() {
        if !monty_runtime_available_for_test() {
            return;
        }
        let _guard = MONTY_TEST_LOCK.lock().await;
        let kv = Arc::new(MockKvStore::default());
        let scheduler = Arc::new(MockScheduler::default());
        let cp = control_plane(kv, scheduler);
        let namespace = "Tenant:test:Workspace:main";
        let spec = code_and_file_spec(&["run"], &["read", "create"]);
        execute_tool_for_session(
            &cp,
            namespace,
            "analyst",
            "session-1",
            &spec,
            CREATE_FILE_TOOL,
            &json!({
                "path": "/datasets/tool.txt",
                "content": "hello tool",
                "media_type": "text/plain"
            }),
            &Config::default(),
        )
        .await
        .unwrap()
        .unwrap();

        let output = execute_tool_for_session(
            &cp,
            namespace,
            "analyst",
            "session-1",
            &spec,
            RUN_PYTHON_CODE_TOOL,
            &json!({
                "code": "talon_tool('read_file', {'path': '/datasets/tool.txt'})",
                "timeout_ms": 5000
            }),
            &Config::default(),
        )
        .await
        .unwrap()
        .unwrap();
        let value: Value = serde_json::from_str(&output).unwrap();
        assert_eq!(value["value"], json!({"String": "hello tool"}));

        let mut files_disabled = Config::default();
        files_disabled.capabilities.insert(
            "files".to_string(),
            CapabilityGate {
                actions: HashMap::from([(String::from("read"), false)]),
            },
        );
        let gate_error = execute_tool_for_session(
            &cp,
            namespace,
            "analyst",
            "session-1",
            &spec,
            RUN_PYTHON_CODE_TOOL,
            &json!({
                "code": "talon_tool('read_file', {'path': '/datasets/tool.txt'})",
                "timeout_ms": 5000
            }),
            &files_disabled,
        )
        .await
        .unwrap_err()
        .to_string();
        assert!(
            gate_error.contains("capability 'files:read' is disabled by deployment configuration"),
            "{gate_error}"
        );

        let error = execute_tool_for_session(
            &cp,
            namespace,
            "analyst",
            "session-1",
            &spec,
            RUN_PYTHON_CODE_TOOL,
            &json!({
                "code": "talon_tool('run_python_code', {'code': '1 + 1'})",
                "timeout_ms": 5000
            }),
            &Config::default(),
        )
        .await
        .unwrap_err()
        .to_string();
        assert!(error.contains("run_python_code cannot be called from code"));
    }

    fn monty_runtime_available_for_test() -> bool {
        if std::env::var_os("TALON_MONTY_BIN").is_some() {
            return true;
        }
        std::process::Command::new("sh")
            .arg("-c")
            .arg("command -v monty")
            .output()
            .map(|output| output.status.success())
            .unwrap_or(false)
    }
}
