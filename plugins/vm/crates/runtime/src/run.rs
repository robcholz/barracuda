use alloc::rc::Rc;
use alloc::string::{String, ToString};
use alloc::vec::Vec;
use core::cell::Cell;
use core::future::Future as _;
use core::task::Poll;

use barracuda_lua::{Error as LuaError, ErrorKind as LuaErrorKind, LuaExecution};
use barracuda_runtime_utils::oneshot;
use barracuda_vm_builtin_packages::{
    BuiltinPackages,
    io::{Input as LuaInput, Output as LuaOutput},
};
use barracuda_vm_package_api::{LuaPackageRegistry, LuaPackageScope};
use embassy_time::{Duration, Instant, Timer};

use crate::memory::VmMemoryLease;
use crate::runtime::{RunControl, VM_YIELD_DELAY_MILLIS, VmYieldSignal};
use crate::vm::VmProgressSender;
use crate::{VmExecutionError, VmLimits, VmRunCompletion, VmRunOutcome, VmRunProgress};

const MAX_OUTPUT_BYTES_PER_RUN: usize = 64 * 1024;
const MAX_OUTPUT_LINES_PER_RUN: usize = 1024;

struct ExecutionError {
    kind: VmExecutionError,
    diagnostic: String,
}

impl ExecutionError {
    fn new(kind: VmExecutionError, diagnostic: &str) -> Self {
        Self {
            kind,
            diagnostic: diagnostic.to_string(),
        }
    }
}

pub(crate) struct ExecutionJob {
    pub(crate) run_id: u32,
    pub(crate) source: String,
    pub(crate) control: RunControl,
    pub(crate) memory: VmMemoryLease,
    pub(crate) limits: VmLimits,
    pub(crate) builtin_packages: BuiltinPackages,
    pub(crate) package_registry: LuaPackageRegistry,
    pub(crate) package_scope: LuaPackageScope,
    pub(crate) progress: VmProgressSender,
    pub(crate) completion: oneshot::Sender<VmRunCompletion>,
}

pub(crate) async fn execute_run(job: ExecutionJob) {
    let ExecutionJob {
        run_id,
        source,
        control,
        memory,
        limits,
        builtin_packages,
        package_registry,
        package_scope,
        progress,
        completion,
    } = job;
    let mut output = Vec::new();
    let mut pending_output = String::new();
    let mut output_bytes = 0_usize;
    let mut result = drive_execution(
        &mut output,
        &mut pending_output,
        &mut output_bytes,
        ExecutionSetup {
            source,
            control: &control,
            limits,
            builtin_packages,
            package_registry,
            package_scope,
            progress: &progress,
            yield_signal: VmYieldSignal::default(),
            memory: &memory,
        },
    )
    .await;
    if !pending_output.is_empty() {
        if output.len() >= MAX_OUTPUT_LINES_PER_RUN {
            result = Err(ExecutionError::new(
                VmExecutionError::LuaRuntime,
                "Lua output limit exceeded",
            ));
        } else {
            output.push(pending_output);
        }
    }
    let result = if control.is_cancelled() {
        VmRunCompletion {
            run_id,
            outcome: VmRunOutcome::Cancelled,
            output,
            error: None,
            diagnostic: None,
        }
    } else {
        match result {
            Ok(()) => VmRunCompletion {
                run_id,
                outcome: VmRunOutcome::Success,
                output,
                error: None,
                diagnostic: None,
            },
            Err(error) => VmRunCompletion {
                run_id,
                outcome: VmRunOutcome::Error,
                output,
                error: Some(error.kind),
                diagnostic: Some(error.diagnostic),
            },
        }
    };
    match result.outcome {
        VmRunOutcome::Error => log::warn!(
            "VM run {run_id} failed: {:?} {}",
            result.error,
            result.diagnostic.as_deref().unwrap_or_default()
        ),
        outcome => log::info!(
            "VM run {run_id} finished: {outcome:?}, {} output line(s)",
            result.output.len()
        ),
    }
    let _ignored = completion.send(result);
}

struct ExecutionSetup<'a> {
    source: String,
    control: &'a RunControl,
    limits: VmLimits,
    builtin_packages: BuiltinPackages,
    package_registry: LuaPackageRegistry,
    package_scope: LuaPackageScope,
    progress: &'a VmProgressSender,
    yield_signal: VmYieldSignal,
    memory: &'a VmMemoryLease,
}

async fn drive_execution(
    output_messages: &mut Vec<String>,
    pending_output: &mut String,
    output_bytes: &mut usize,
    setup: ExecutionSetup<'_>,
) -> Result<(), ExecutionError> {
    let mut lua = unsafe { setup.memory.create_lua() }.map_err(|error| factory_error(&error))?;
    let installed = setup
        .builtin_packages
        .install(&mut lua)
        .map_err(|error| ExecutionError::new(VmExecutionError::VmConfigure, error.message()))?;
    let (lua_input, mut output) = installed.into_io();
    setup
        .package_registry
        .install_scoped(&mut lua, &setup.package_scope)
        .map_err(|error| ExecutionError::new(VmExecutionError::VmConfigure, error.message()))?;
    let interval = setup.limits.instruction_hook_interval();
    let instructions = Rc::new(Cell::new(0_u64));
    lua.set_instruction_hook(interval, {
        let yield_signal = setup.yield_signal.clone();
        let instructions = Rc::clone(&instructions);
        move || {
            instructions.set(instructions.get().saturating_add(u64::from(interval)));
            yield_signal.mark();
        }
    })
    .map_err(|error| ExecutionError::new(VmExecutionError::VmConfigure, error.message()))?;

    let mut deadline =
        Instant::now().saturating_add(Duration::from_millis(setup.limits.deadline_millis()));
    let mut execution = lua.run(&setup.source);
    loop {
        match next_execution_event(
            &lua_input,
            &mut output,
            &mut execution,
            &setup.yield_signal,
            setup.control,
            deadline,
        )
        .await
        {
            ExecutionEvent::Output(Some(message)) => {
                append_output(output_messages, pending_output, output_bytes, &message)?
            }
            ExecutionEvent::Output(None) => {}
            ExecutionEvent::InputRequired(true) => {
                setup.progress.send(VmRunProgress::InputRequired {
                    run_id: setup.control.run_id(),
                });
                let waiting = Instant::now();
                let input = setup.control.next_input().await;
                deadline = deadline.saturating_add(waiting.elapsed());
                match input {
                    Some(input) => lua_input.send(input.as_str()).await.map_err(|error| {
                        ExecutionError::new(VmExecutionError::LuaRuntime, error.message())
                    })?,
                    None if setup.control.is_cancelled() => return Ok(()),
                    None => lua_input.close(),
                }
            }
            ExecutionEvent::InputRequired(false) => lua_input.close(),
            ExecutionEvent::Complete(result) => {
                lua_input.close();
                while let Some(message) = output.next().await {
                    append_output(output_messages, pending_output, output_bytes, &message)?;
                }
                return result.map_err(|error| execution_error(&error));
            }
            ExecutionEvent::Yielded => {
                if instructions.get() > setup.limits.instruction_budget() {
                    return Err(ExecutionError::new(
                        VmExecutionError::InstructionLimit,
                        "Lua instruction budget exceeded",
                    ));
                }
                Timer::after_millis(VM_YIELD_DELAY_MILLIS).await;
            }
            ExecutionEvent::TimedOut => {
                return Err(ExecutionError::new(
                    VmExecutionError::Timeout,
                    "Lua execution deadline exceeded",
                ));
            }
            ExecutionEvent::Cancelled => return Ok(()),
        }
    }
}

fn append_output(
    output_messages: &mut Vec<String>,
    pending_output: &mut String,
    output_bytes: &mut usize,
    chunk: &str,
) -> Result<(), ExecutionError> {
    *output_bytes = output_bytes.checked_add(chunk.len()).ok_or_else(|| {
        ExecutionError::new(VmExecutionError::LuaRuntime, "Lua output limit exceeded")
    })?;
    if *output_bytes > MAX_OUTPUT_BYTES_PER_RUN {
        return Err(ExecutionError::new(
            VmExecutionError::LuaRuntime,
            "Lua output limit exceeded",
        ));
    }

    pending_output.push_str(chunk);
    while let Some(newline) = pending_output.find('\n') {
        if output_messages.len() >= MAX_OUTPUT_LINES_PER_RUN {
            pending_output.clear();
            return Err(ExecutionError::new(
                VmExecutionError::LuaRuntime,
                "Lua output limit exceeded",
            ));
        }
        let remainder = pending_output.split_off(newline.saturating_add(1));
        pending_output.truncate(newline);
        output_messages.push(core::mem::replace(pending_output, remainder));
    }
    Ok(())
}

enum ExecutionEvent {
    Output(Option<String>),
    InputRequired(bool),
    Complete(barracuda_lua::Result<()>),
    Yielded,
    TimedOut,
    Cancelled,
}

async fn next_execution_event(
    input: &LuaInput,
    output: &mut LuaOutput,
    execution: &mut LuaExecution,
    yield_signal: &VmYieldSignal,
    control: &RunControl,
    deadline: Instant,
) -> ExecutionEvent {
    let mut timeout = core::pin::pin!(Timer::at(deadline));
    let mut next_output = core::pin::pin!(output.next());
    let mut next_input_request = core::pin::pin!(input.next_request());
    core::future::poll_fn(|context| {
        if control.is_cancelled() {
            return Poll::Ready(ExecutionEvent::Cancelled);
        }
        // A fresh Timer is never ready on its first poll; it only wakes us.
        if Instant::now() >= deadline {
            return Poll::Ready(ExecutionEvent::TimedOut);
        }
        let _wakes_at_deadline = timeout.as_mut().poll(context);
        if let Poll::Ready(message) = next_output.as_mut().poll(context) {
            return Poll::Ready(ExecutionEvent::Output(message));
        }
        if let Poll::Ready(requested) = next_input_request.as_mut().poll(context) {
            return Poll::Ready(ExecutionEvent::InputRequired(requested));
        }
        match core::pin::Pin::new(&mut *execution).poll(context) {
            Poll::Ready(result) => Poll::Ready(ExecutionEvent::Complete(result)),
            Poll::Pending if yield_signal.take() => Poll::Ready(ExecutionEvent::Yielded),
            Poll::Pending => {
                control.register_execution_waker(context.waker());
                Poll::Pending
            }
        }
    })
    .await
}

fn factory_error(error: &LuaError) -> ExecutionError {
    let kind = match error.kind() {
        LuaErrorKind::Create => VmExecutionError::VmCreate,
        LuaErrorKind::Memory => VmExecutionError::LuaMemory,
        LuaErrorKind::Load
        | LuaErrorKind::Runtime
        | LuaErrorKind::Conversion
        | LuaErrorKind::UnexpectedYield => VmExecutionError::VmConfigure,
    };
    ExecutionError::new(kind, error.message())
}

fn execution_error(error: &LuaError) -> ExecutionError {
    let kind = match error.kind() {
        LuaErrorKind::Load => VmExecutionError::LuaLoad,
        LuaErrorKind::Memory => VmExecutionError::LuaMemory,
        LuaErrorKind::UnexpectedYield => VmExecutionError::UnexpectedYield,
        LuaErrorKind::Create | LuaErrorKind::Runtime | LuaErrorKind::Conversion => {
            VmExecutionError::LuaRuntime
        }
    };
    ExecutionError::new(kind, error.message())
}
