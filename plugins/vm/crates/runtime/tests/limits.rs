//! Per-run instruction budget and wall-clock deadline. Kept in its own test
//! binary because its runaway scripts hold VM task slots, which are shared by
//! every test in a process, for about a second.

#![allow(clippy::expect_used)]
#![allow(missing_docs)]

use std::sync::mpsc::{SyncSender, sync_channel};
use std::time::Duration;

use barracuda_vm_package_api::LuaPackageRegistry;
use barracuda_vm_runtime::{
    SeedSource, Vm, VmExecutionError, VmInputRequest, VmLimits, VmRunCompletion, VmRunOutcome,
    VmRunProgress, VmRunRequest, VmRunUpdate,
};
use embassy_executor::{Executor, Spawner};
use embassy_time::Timer;

async fn completion_of(vm: &Vm, source: &str) -> Result<VmRunCompletion, String> {
    let mut run = vm
        .run(VmRunRequest {
            source: source.into(),
        })
        .map_err(|error| error.to_string())?;
    loop {
        if let VmRunUpdate::Completed(completion) =
            run.next_update().await.map_err(|error| error.to_string())?
        {
            return Ok(completion);
        }
    }
}

#[embassy_executor::task]
async fn exercise_vm_limits(spawner: Spawner, completed: SyncSender<Result<(), String>>) {
    let result = async {
        let budgeted = Vm::new(LuaPackageRegistry::new(), SeedSource::unavailable())
            .map_err(|error| error.to_string())?
            .with_limits(VmLimits::new(1_000, 3_000, 10_000));
        budgeted.start(spawner).map_err(|error| error.to_string())?;
        let completion = completion_of(&budgeted, "while true do end").await?;
        if completion.error != Some(VmExecutionError::InstructionLimit) {
            return Err(format!("budget was not enforced: {completion:?}"));
        }

        let timed = Vm::new(LuaPackageRegistry::new(), SeedSource::unavailable())
            .map_err(|error| error.to_string())?
            .with_limits(VmLimits::new(1_000, u64::MAX, 300));
        timed.start(spawner).map_err(|error| error.to_string())?;
        let completion = completion_of(&timed, "while true do end").await?;
        if completion.error != Some(VmExecutionError::Timeout) {
            return Err(format!("deadline was not enforced: {completion:?}"));
        }

        let mut run = timed
            .run(VmRunRequest {
                source: "print(io.read())".into(),
            })
            .map_err(|error| error.to_string())?;
        let run_id = run.run_id();
        let update = run.next_update().await.map_err(|error| error.to_string())?;
        if update != VmRunUpdate::Progress(VmRunProgress::InputRequired { run_id }) {
            return Err(format!("unexpected VM progress: {update:?}"));
        }
        Timer::after_millis(500).await;
        timed
            .input(VmInputRequest {
                run_id,
                input: Some("waited".into()),
                eof: None,
            })
            .map_err(|error| format!("{error:?}"))?;
        loop {
            if let VmRunUpdate::Completed(completion) =
                run.next_update().await.map_err(|error| error.to_string())?
            {
                if completion.outcome != VmRunOutcome::Success || completion.output != ["waited"] {
                    return Err(format!(
                        "input wait counted against the deadline: {completion:?}"
                    ));
                }
                return Ok(());
            }
        }
    }
    .await;
    let _ignored = completed.send(result);
}

#[test]
fn instruction_budget_and_deadline_end_runaway_scripts() {
    let (completed, result) = sync_channel(1);
    std::thread::spawn(move || {
        let executor = Box::leak(Box::new(Executor::new()));
        executor.run(|spawner| {
            spawner.spawn(exercise_vm_limits(spawner, completed).expect("spawn VM limits test"));
        });
    });

    result
        .recv_timeout(Duration::from_secs(10))
        .expect("VM limits test timed out")
        .expect("VM limits test failed");
}
