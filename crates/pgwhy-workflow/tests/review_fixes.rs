//! Regression tests for the Workflows v2 engine review findings (recovery gates, paused retry).

mod support;

use pgwhy_core::config::EnvTag;
use pgwhy_workflow::history::*;
use pgwhy_workflow::*;
use support::*;

#[tokio::test]
async fn recovery_actions_on_a_production_target_need_the_typed_name() {
    let h = Harness::new();
    let mut plan = h.plan(ReplaceStrategy::StagingSwap);
    plan.pause_before_swap = true;
    plan.target.env_tag = EnvTag::Production;
    let db = plan.target.database.clone();
    let rec = h.run(plan).await;
    assert_eq!(
        rec.status,
        RunStatus::PausedForInspection,
        "{:?}",
        rec.error
    );

    for typed in [None, Some("wrong")] {
        let e = h
            .engine
            .perform_confirmed(&rec.run_id, ActionKind::CompleteSwap, typed)
            .await
            .unwrap_err();
        assert_eq!(e.kind, pgwhy_core::ErrorKind::Refused, "{e:?}");
    }
    let e = h
        .engine
        .perform(&rec.run_id, ActionKind::DropStaging)
        .await
        .unwrap_err();
    assert_eq!(e.kind, pgwhy_core::ErrorKind::Refused);

    let done = h
        .engine
        .perform_confirmed(&rec.run_id, ActionKind::CompleteSwap, Some(&db))
        .await
        .unwrap();
    assert_eq!(done.status, RunStatus::Succeeded, "{:?}", done.error);
}

#[tokio::test]
async fn a_paused_run_retries_transforms_from_a_fresh_restore_not_the_transformed_staging() {
    let h = Harness::new();
    let mut plan = h.plan(ReplaceStrategy::StagingSwap);
    plan.pause_before_swap = true;
    let rec = h.run(plan).await;
    assert_eq!(rec.status, RunStatus::PausedForInspection);
    let retry = rec.action(ActionKind::Retry).expect("retry offered");
    let r = retry.retry.as_ref().unwrap();
    assert_eq!(r.begins_at, StepId::CreateDatabase);
    assert!(r.reuses_backup);
    assert!(!r.reuses_work_db);
}

mod pins {
    use super::*;
    use pgwhy_workflow::pipeline::{SqlStepBody, StepKind, VerifyAssertion, WorkflowStep};

    fn sql(id: &str, sql: &str) -> WorkflowStep {
        WorkflowStep {
            id: id.into(),
            name: id.into(),
            enabled: true,
            no_transaction: false,
            kind: StepKind::Sql {
                body: SqlStepBody::Inline { sql: sql.into() },
            },
        }
    }

    fn verify(id: &str, table: &str) -> WorkflowStep {
        WorkflowStep {
            id: id.into(),
            name: id.into(),
            enabled: true,
            no_transaction: false,
            kind: StepKind::Verify {
                assertion: VerifyAssertion::ZeroRows {
                    schema: "public".into(),
                    table: table.into(),
                    conditions: Vec::new(),
                    combinator: Default::default(),
                },
            },
        }
    }

    #[test]
    fn the_transform_pin_follows_transform_steps_only() {
        let e = entry("a", 1, EnvTag::Local);
        let mut wf = workflow(&e, &e, ReplaceStrategy::StagingSwap);
        wf.steps = vec![sql("t1", "update t set a = 1"), verify("v1", "a")];
        let (all, tr) = pgwhy_workflow::retry::pipeline_pins(&wf, None).unwrap();
        wf.steps[1] = verify("v1", "b");
        let (all2, tr2) = pgwhy_workflow::retry::pipeline_pins(&wf, None).unwrap();
        assert_ne!(all, all2);
        assert_eq!(tr, tr2, "a trailing step changed, transforms did not");
        wf.steps[0] = sql("t1", "update t set a = 2");
        let (_, tr3) = pgwhy_workflow::retry::pipeline_pins(&wf, None).unwrap();
        assert_ne!(tr, tr3);
    }
}
