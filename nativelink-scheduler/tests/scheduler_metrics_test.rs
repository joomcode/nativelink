// Copyright 2026 The NativeLink Authors. All rights reserved.
//
// Licensed under the Functional Source License, Version 1.1, Apache 2.0 Future License (the "License");
// you may not use this file except in compliance with the License.
// You may obtain a copy of the License at
//
//    See LICENSE file for details
//
// Unless required by applicable law or agreed to in writing, software
// distributed under the License is distributed on an "AS IS" BASIS,
// WITHOUT WARRANTIES OR CONDITIONS OF ANY KIND, either express or implied.
// See the License for the specific language governing permissions and
// limitations under the License.

// The metrics that the scheduler reports for an execution SLI. Each test uses
// its own scheduler instance name, because tests share the global metrics.

use core::time::Duration;
use std::sync::Arc;
use std::time::UNIX_EPOCH;

use futures::StreamExt;
use mock_instant::thread_local::MockClock;
use nativelink_error::{Code, Error, make_err};
use nativelink_macro::nativelink_test;
use nativelink_scheduler::default_scheduler_factory::memory_awaited_action_db_factory;
use nativelink_scheduler::simple_scheduler_state_manager::SimpleSchedulerStateManager;
use nativelink_util::action_messages::{ActionResult, ActionStage, OperationId, WorkerId};
use nativelink_util::common::DigestInfo;
use nativelink_util::instant_wrapper::MockInstantWrapped;
use nativelink_util::metrics_for_tests;
use nativelink_util::operation_state_manager::{
    ActionStateResult, ClientStateManager, MatchingEngineStateManager, OperationFilter,
    OperationStageFlags, UpdateOperationType, WorkerStateManager,
};
use pretty_assertions::assert_eq;
use tokio::sync::Notify;
use utils::scheduler_utils::make_base_action_info;

mod utils {
    pub(crate) mod scheduler_utils;
}

const COMPLETION_INSTANCE: &str = "completion_test";
const QUEUE_TIME_INSTANCE: &str = "queue_time_test";

fn state_manager(
    instance_name: &str,
    max_job_retries: usize,
) -> Arc<impl ClientStateManager + MatchingEngineStateManager + WorkerStateManager> {
    let task_change_notify = Arc::new(Notify::new());
    SimpleSchedulerStateManager::new(
        max_job_retries,
        Duration::from_hours(1),
        Duration::from_hours(1),
        Duration::ZERO,
        memory_awaited_action_db_factory(0, &task_change_notify, MockInstantWrapped::default),
        MockInstantWrapped::default,
        None,
        instance_name,
    )
}

/// Adds an action and returns its operation id and the client subscription,
/// which must stay alive for the action to stay in the database.
async fn add_action(
    manager: &(impl ClientStateManager + MatchingEngineStateManager),
    digest_byte: u8,
) -> Result<(OperationId, Box<dyn ActionStateResult>), Error> {
    let digest = DigestInfo::new([digest_byte; 32], 1);
    let action_info = make_base_action_info(UNIX_EPOCH + MockClock::time(), digest);
    let client = manager
        .add_action(OperationId::default(), action_info)
        .await?;
    let mut stream = MatchingEngineStateManager::filter_operations(
        manager,
        OperationFilter {
            stages: OperationStageFlags::Queued,
            action_digest: Some(digest),
            ..Default::default()
        },
    )
    .await?;
    let state = stream
        .next()
        .await
        .ok_or_else(|| make_err!(Code::NotFound, "Action is not queued"))?;
    let (_, operation_id, _) = state.as_action_info_and_operation_id().await?;
    Ok((operation_id, client))
}

fn completed(instance: &str, result: &str, reason: Option<&str>) -> u64 {
    let mut attrs = vec![
        ("execution_instance", instance),
        ("execution_result", result),
    ];
    if let Some(reason) = reason {
        attrs.push(("execution_failure_reason", reason));
    }
    metrics_for_tests::value("execution_completed_count", &attrs)
}

#[nativelink_test]
async fn counts_each_completion_once_with_its_failure_reason() -> Result<(), Error> {
    metrics_for_tests::install();
    let manager = state_manager(COMPLETION_INSTANCE, 0);
    let worker = WorkerId("worker".to_string());

    // A worker error with no retries left: a failure of the build farm.
    let (exhausted, _client1) = add_action(&*manager, 1).await?;
    manager.assign_operation(&exhausted, Ok(&worker)).await?;
    manager
        .update_operation(
            &exhausted,
            &worker,
            UpdateOperationType::UpdateWithError(make_err!(Code::Internal, "worker failed")),
        )
        .await?;

    // The action ran past its timeout: the worker reports it in the result.
    let (timed_out, _client2) = add_action(&*manager, 2).await?;
    manager.assign_operation(&timed_out, Ok(&worker)).await?;
    manager
        .update_operation(
            &timed_out,
            &worker,
            UpdateOperationType::UpdateWithActionStage(ActionStage::Completed(ActionResult {
                error: Some(make_err!(Code::DeadlineExceeded, "action timed out")),
                ..ActionResult::default()
            })),
        )
        .await?;

    // A failing build step is a successful execution.
    let (exit_one, _client3) = add_action(&*manager, 3).await?;
    manager.assign_operation(&exit_one, Ok(&worker)).await?;
    manager
        .update_operation(
            &exit_one,
            &worker,
            UpdateOperationType::UpdateWithActionStage(ActionStage::Completed(ActionResult {
                exit_code: 1,
                ..ActionResult::default()
            })),
        )
        .await?;

    assert_eq!(
        completed(COMPLETION_INSTANCE, "failure", Some("retries_exhausted")),
        1
    );
    assert_eq!(
        completed(COMPLETION_INSTANCE, "failure", Some("action_timeout")),
        1
    );
    assert_eq!(completed(COMPLETION_INSTANCE, "success", None), 1);
    // Only this test completes actions, so any other series is a duplicate.
    assert_eq!(
        metrics_for_tests::value("execution_completed_count", &[]),
        3
    );
    // The last attempt completes the action. It is not a retry.
    assert_eq!(
        metrics_for_tests::value(
            "execution_retry_count",
            &[("execution_instance", COMPLETION_INSTANCE)]
        ),
        0
    );
    Ok(())
}

#[nativelink_test]
async fn queue_time_of_a_retry_starts_at_the_requeue() -> Result<(), Error> {
    metrics_for_tests::install();
    let manager = state_manager(QUEUE_TIME_INSTANCE, 1);
    let worker = WorkerId("worker".to_string());
    MockClock::set_time(Duration::from_secs(1000));

    let (operation_id, _client) = add_action(&*manager, 4).await?;
    MockClock::advance(Duration::from_secs(10));
    manager.assign_operation(&operation_id, Ok(&worker)).await?;

    // The first attempt runs for 50 seconds, then the worker fails it.
    MockClock::advance(Duration::from_secs(50));
    manager
        .update_operation(
            &operation_id,
            &worker,
            UpdateOperationType::UpdateWithError(make_err!(Code::Unavailable, "worker failed")),
        )
        .await?;
    MockClock::advance(Duration::from_secs(5));
    manager.assign_operation(&operation_id, Ok(&worker)).await?;

    let queue_time =
        |name: &str| metrics_for_tests::value(name, &[("execution_instance", QUEUE_TIME_INSTANCE)]);
    assert_eq!(queue_time("execution_queue_time"), 2);
    // 10 s before the first attempt and 5 s before the retry, not 65 s.
    assert_eq!(queue_time("execution_queue_time_sum"), 15);
    assert_eq!(
        metrics_for_tests::value(
            "execution_retry_count",
            &[("execution_instance", QUEUE_TIME_INSTANCE)]
        ),
        1
    );
    Ok(())
}
