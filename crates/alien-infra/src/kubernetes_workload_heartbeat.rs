use alien_core::{
    HeartbeatBackend, KubernetesWorkloadKind, Platform, ResourceHeartbeat, ResourceType,
};
use alien_error::{AlienError, Context};
use alien_k8s_clients::read_kubernetes_workload;
pub use alien_k8s_clients::{
    label_selector, KubernetesWorkload, KubernetesWorkloadDataKind, KubernetesWorkloadReadInput,
};
use k8s_openapi::{
    api::apps::v1::{Deployment, StatefulSet},
    chrono::Utc,
};

use crate::core::ResourceControllerContext;
use crate::error::{ErrorData, Result};

pub(crate) const KUBERNETES_WORKLOAD_READY_MAX_POLLS: u32 = 360; // 360 * 5s = 30 minutes

/// Polls (5 s apart) a re-apply whose pod template did not change waits for readiness: nothing
/// rolls, so the workload is either already healthy or still failing, and 2 minutes (the ready
/// hold plus a margin) tells which.
pub(crate) const UNCHANGED_REAPPLY_MAX_POLLS: u32 = 24;

/// The polls an update waits for readiness: the full rollout limit when the apply changed the
/// pod template (pods roll), the short bound when it did not.
pub(crate) fn update_wait_max_polls(template_unchanged: bool) -> u32 {
    if template_unchanged {
        UNCHANGED_REAPPLY_MAX_POLLS
    } else {
        KUBERNETES_WORKLOAD_READY_MAX_POLLS
    }
}

/// How long a Running workload may stay not ready, from the first not-ready check, before its
/// refresh fails. A node that joins with its pod still pulling an image, or a pod that restarts,
/// is not ready for a minute or two; five minutes separates that from a workload that is down.
pub(crate) const REFRESH_NOT_READY_BOUND_SECS: i64 = 300;

/// Since when a Running workload has been not ready. A ready check clears it, so a workload that
/// recovers starts a new bound the next time it is not ready.
#[derive(Debug, Clone, Default, PartialEq, serde::Serialize, serde::Deserialize)]
#[serde(rename_all = "camelCase")]
pub(crate) struct NotReadyObservations {
    #[serde(default)]
    since_unix: Option<i64>,
}

impl NotReadyObservations {
    /// Records a not-ready observation; true once the workload has been not ready for
    /// `REFRESH_NOT_READY_BOUND_SECS` since the first one.
    pub(crate) fn observe(&mut self, now_unix: i64) -> bool {
        let since = *self.since_unix.get_or_insert(now_unix);
        now_unix.saturating_sub(since) >= REFRESH_NOT_READY_BOUND_SECS
    }

    pub(crate) fn clear(&mut self) {
        *self = Self::default();
    }

    /// Whether a not-ready bound is running.
    pub(crate) fn is_active(&self) -> bool {
        self.since_unix.is_some()
    }

    /// A workload that has been not ready since `since_unix` (tests).
    #[cfg(test)]
    pub(crate) fn since(since_unix: i64) -> Self {
        Self {
            since_unix: Some(since_unix),
        }
    }

    /// The outcome of a not-ready refresh check. Inside the bound the check is repeated without
    /// an error (the resource stays Running, checked again after the returned delay); past it the error is final so the resource reaches
    /// RefreshFailed. While a refresh-failed resource is re-checked (`recovering`) the error stays
    /// retryable and nothing is counted. The error code is `WORKLOAD_NOT_READY` either way.
    pub(crate) fn outcome(
        &mut self,
        mut error: alien_error::AlienError<ErrorData>,
        recovering: bool,
        now_unix: i64,
    ) -> Result<std::time::Duration> {
        if recovering {
            return Err(error);
        }
        if self.observe(now_unix) {
            error.retryable = false;
            return Err(error);
        }
        Ok(std::time::Duration::from_secs(10))
    }
}

/// Text of the reason for a pod that keeps exiting with an error while it is polled in the
/// Running or Terminated state (not Waiting), so no back-off reason is visible.
const CRASH_LOOP_MARKER: &str = "is crash-looping";

/// Restarts of a not-ready container, with a non-zero last exit code, that count as a crash loop.
const CRASH_LOOP_MIN_RESTARTS: i32 = 2;
/// The last crash must be this recent (seconds) for a pod to count as crash-looping.
const CRASH_LOOP_RECENT_SECS: i64 = 600;

/// Pod reasons that will not clear by waiting: an update over them fails now.
const FAIL_FAST_POD_REASONS: [&str; 5] = [
    "CrashLoopBackOff",
    CRASH_LOOP_MARKER,
    "ImagePullBackOff",
    "ErrImagePull",
    "CreateContainerConfigError",
];

/// Restarts a pod of the new revision needs before a rollout fails now, without waiting for its
/// budget: the first restarts are ordinary start-up trouble (a database that is not up yet).
const CRASH_LOOP_FAIL_FAST_RESTARTS: i32 = 3;
/// How long a pod of the new revision may be unable to pull its image, or wait on a rejected
/// configuration, before the rollout fails now: registries have short outages, and the Secret or
/// ConfigMap a pod references is often created moments later.
const START_FAIL_FAST_GRACE_SECS: i64 = 120;

/// Whether an update wait that ran out of time, over a pod template that did not change, goes
/// back to the refresh check (which looks again later) instead of failing the update. An update
/// failure is never re-checked; a workload that is slowly recovering (waiting for a node, a slow
/// pull) must not get stuck there. A crash loop or an image back-off fails now.
pub(crate) fn unchanged_update_rechecks(
    template_unchanged: bool,
    pod_reason: Option<&str>,
) -> bool {
    template_unchanged
        && !pod_reason.is_some_and(|reason| {
            FAIL_FAST_POD_REASONS
                .iter()
                .any(|code| reason.contains(code))
        })
}

/// Kubernetes omits replica counters when their value is zero.
pub(crate) fn deployment_has_ready_replicas(deployment: &Deployment) -> bool {
    let Some(status) = &deployment.status else {
        return false;
    };
    let desired = deployment
        .spec
        .as_ref()
        .and_then(|spec| spec.replicas)
        .unwrap_or(1);
    let ready = status.ready_replicas.unwrap_or(0);
    if desired == 0 {
        return status.observed_generation.unwrap_or(0)
            >= deployment.metadata.generation.unwrap_or(1)
            && ready == 0
            && status.replicas.unwrap_or(0) == 0;
    }
    // Do not report drift while Kubernetes is replacing or scaling replicas.
    ready > 0
        && (ready >= status.replicas.unwrap_or(0)
            || status.observed_generation.unwrap_or(0)
                < deployment.metadata.generation.unwrap_or(1)
            || status.updated_replicas.unwrap_or(0) < desired
            || status.replicas.unwrap_or(0) != desired)
}

/// Kubernetes sets `Progressing=False` with this reason when a rollout makes no progress for
/// the Deployment's `progressDeadlineSeconds`.
pub(crate) fn deployment_progress_deadline_exceeded(deployment: &Deployment) -> bool {
    deployment
        .status
        .as_ref()
        .and_then(|status| status.conditions.as_ref())
        .is_some_and(|conditions| {
            conditions.iter().any(|condition| {
                condition.type_ == "Progressing"
                    && condition.reason.as_deref() == Some("ProgressDeadlineExceeded")
            })
        })
        // The condition belongs to the generation Kubernetes last observed. After a new spec
        // is applied it describes the previous rollout until the controller observes the new one.
        && deployment.status.as_ref().and_then(|s| s.observed_generation).unwrap_or(0)
            >= deployment.metadata.generation.unwrap_or(1)
}

/// Whether Kubernetes is still rolling out a new revision of the Deployment, judged from its
/// own status and not from elapsed time. A stuck rollout ends when Kubernetes sets
/// `Progressing=False` (ProgressDeadlineExceeded), after which this is false.
pub(crate) fn deployment_rollout_in_progress(deployment: &Deployment) -> bool {
    let Some(status) = &deployment.status else {
        return false;
    };
    let desired = deployment
        .spec
        .as_ref()
        .and_then(|spec| spec.replicas)
        .unwrap_or(1);
    if deployment_progress_deadline_exceeded(deployment) {
        // Kubernetes gave up on this rollout: no pod becoming ready can be waited for.
        return false;
    }
    let progressing_on_new_replica_set = status.conditions.iter().flatten().any(|condition| {
        condition.type_ == "Progressing"
            && condition.status == "True"
            && condition.reason.as_deref() != Some("NewReplicaSetAvailable")
    });
    status.observed_generation.unwrap_or(0) < deployment.metadata.generation.unwrap_or(1)
        || progressing_on_new_replica_set
        || status.updated_replicas.unwrap_or(0) < desired
        || status.replicas.unwrap_or(0) > status.updated_replicas.unwrap_or(0)
}

/// Whether Kubernetes is still rolling out a new revision of the StatefulSet.
pub(crate) fn statefulset_rollout_in_progress(statefulset: &StatefulSet) -> bool {
    let Some(status) = &statefulset.status else {
        return false;
    };
    let revision_differs = match (&status.current_revision, &status.update_revision) {
        (Some(current), Some(update)) => current != update,
        _ => false,
    };
    status.observed_generation.unwrap_or(0) < statefulset.metadata.generation.unwrap_or(1)
        || revision_differs
        || status.updated_replicas.unwrap_or(0) < status.replicas
}

/// How long a StatefulSet rollout may take. StatefulSets have no progress deadline of their own;
/// this matches the default `progressDeadlineSeconds` of a Deployment.
pub(crate) const STATEFULSET_ROLLOUT_DEADLINE_SECS: i64 = 600;
const DEFAULT_PROGRESS_DEADLINE_SECS: i64 = 600;

/// Consecutive healthy checks a failed resource needs before it returns to Running, so a pod
/// that crash-loops does not flip the resource between Running and RefreshFailed on every
/// check. Checks are 10 s apart, so the third healthy check comes 20 s after the first.
pub(crate) const RECOVERY_HEALTHY_CHECKS: u32 = 3;

/// An unfinished rollout of one revision of a workload.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct RolloutProbe {
    /// Identifies the revision being rolled out; a new revision starts a new time bound.
    pub key: String,
    pub deadline_secs: i64,
}

/// When the controller first saw a rollout of one revision.
#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub struct RolloutWatch {
    pub key: String,
    pub first_seen_unix: i64,
    /// Since when the workload has been fully rolled out and ready. The watch is dropped only
    /// after that holds for `ROLLOUT_COMPLETE_WINDOW_SECS`, so pods that flap between ready and
    /// unready cannot restart the time bound. Absent in state written by earlier releases.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub complete_since_unix: Option<i64>,
}

/// How long a rollout must stay complete and ready before its time bound is forgotten: the span
/// of `RECOVERY_HEALTHY_CHECKS` checks `RECOVERY_CHECK_MIN_GAP_SECS` apart.
pub(crate) const ROLLOUT_COMPLETE_WINDOW_SECS: i64 =
    (RECOVERY_HEALTHY_CHECKS as i64 - 1) * RECOVERY_CHECK_MIN_GAP_SECS;

#[derive(Debug, PartialEq, Eq)]
pub(crate) enum RolloutWait {
    /// Not rolling out (or no longer): judge the workload as it is.
    NotRolling,
    /// Still rolling out and inside its time bound.
    Wait,
    /// Rolling out for longer than the bound.
    TimedOut { elapsed_secs: i64 },
}

/// The rollout of the Deployment's current revision, if it is unfinished.
pub(crate) fn deployment_rollout(deployment: &Deployment) -> Option<RolloutProbe> {
    deployment_rollout_in_progress(deployment).then(|| RolloutProbe {
        key: format!("generation-{}", deployment.metadata.generation.unwrap_or(0)),
        deadline_secs: deployment
            .spec
            .as_ref()
            .and_then(|spec| spec.progress_deadline_seconds)
            .map(i64::from)
            .unwrap_or(DEFAULT_PROGRESS_DEADLINE_SECS),
    })
}

/// The rollout of the StatefulSet's current revision, if it is unfinished.
pub(crate) fn statefulset_rollout(statefulset: &StatefulSet) -> Option<RolloutProbe> {
    statefulset_rollout_in_progress(statefulset).then(|| RolloutProbe {
        key: format!(
            "generation-{}-{}",
            statefulset.metadata.generation.unwrap_or(0),
            statefulset
                .status
                .as_ref()
                .and_then(|status| status.update_revision.clone())
                .unwrap_or_default()
        ),
        deadline_secs: STATEFULSET_ROLLOUT_DEADLINE_SECS,
    })
}

/// Measures how long the current rollout has been seen, from the first check that saw it.
/// The count lives in the controller state, so it survives restarts and does not use the
/// executor's retry budget. `fully_ready` is true when every replica is updated and ready on
/// the current generation; only a continuous `ROLLOUT_COMPLETE_WINDOW_SECS` of that ends the
/// watch.
pub(crate) fn track_rollout(
    watch: &mut Option<RolloutWatch>,
    probe: Option<RolloutProbe>,
    fully_ready: bool,
    now_unix: i64,
) -> RolloutWait {
    let Some(probe) = probe else {
        if let Some(existing) = watch {
            if fully_ready {
                let since = *existing.complete_since_unix.get_or_insert(now_unix);
                if now_unix.saturating_sub(since) >= ROLLOUT_COMPLETE_WINDOW_SECS {
                    *watch = None;
                }
            } else {
                existing.complete_since_unix = None;
            }
        }
        return RolloutWait::NotRolling;
    };
    let first_seen = match watch {
        Some(existing) if existing.key == probe.key => {
            existing.complete_since_unix = None;
            existing.first_seen_unix
        }
        _ => {
            *watch = Some(RolloutWatch {
                key: probe.key.clone(),
                first_seen_unix: now_unix,
                complete_since_unix: None,
            });
            now_unix
        }
    };
    let elapsed_secs = now_unix.saturating_sub(first_seen);
    if elapsed_secs >= probe.deadline_secs {
        RolloutWait::TimedOut { elapsed_secs }
    } else {
        RolloutWait::Wait
    }
}

/// Seconds of the progress deadline a Deployment's rollout exceeded, once Kubernetes has
/// given up on it. Old pods can still be serving: the new version is not rolling out.
pub(crate) fn deployment_stalled_rollout(deployment: &Deployment) -> Option<i64> {
    deployment_progress_deadline_exceeded(deployment).then(|| {
        deployment
            .spec
            .as_ref()
            .and_then(|spec| spec.progress_deadline_seconds)
            .map(i64::from)
            .unwrap_or(DEFAULT_PROGRESS_DEADLINE_SECS)
    })
}

/// Whether every replica of the workload is updated and ready on the current generation.
pub(crate) fn workload_fully_ready(workload: &KubernetesWorkload) -> bool {
    match workload {
        KubernetesWorkload::Deployment(deployment) => {
            let Some(status) = &deployment.status else {
                return false;
            };
            let desired = deployment
                .spec
                .as_ref()
                .and_then(|s| s.replicas)
                .unwrap_or(1);
            status.observed_generation.unwrap_or(0) >= deployment.metadata.generation.unwrap_or(1)
                && status.updated_replicas.unwrap_or(0) == desired
                && status.replicas.unwrap_or(0) == desired
                && status.ready_replicas.unwrap_or(0) == desired
        }
        KubernetesWorkload::StatefulSet(statefulset) => {
            let Some(status) = &statefulset.status else {
                return false;
            };
            let desired = statefulset
                .spec
                .as_ref()
                .and_then(|s| s.replicas)
                .unwrap_or(1);
            status.observed_generation.unwrap_or(0) >= statefulset.metadata.generation.unwrap_or(1)
                && status.updated_replicas.unwrap_or(0) == desired
                && status.replicas == desired
                && status.ready_replicas.unwrap_or(0) == desired
        }
        _ => false,
    }
}

/// What the rollout of a workload looks like on this check.
pub(crate) struct RolloutAssessment {
    pub wait: RolloutWait,
    /// Why the rollout is stalled, once Kubernetes or the time bound says so. A stalled rollout
    /// is drift even while old pods still serve.
    pub stall: Option<String>,
}

/// Updates the watch from the workload and says whether to wait for it or call it stalled.
pub(crate) fn assess_rollout(
    watch: &mut Option<RolloutWatch>,
    workload: &KubernetesWorkload,
    now_unix: i64,
) -> RolloutAssessment {
    let probe = match workload {
        KubernetesWorkload::Deployment(deployment) => deployment_rollout(deployment),
        KubernetesWorkload::StatefulSet(statefulset) => statefulset_rollout(statefulset),
        _ => None,
    };
    let wait = track_rollout(watch, probe, workload_fully_ready(workload), now_unix);
    let stall = match (workload, &wait) {
        (KubernetesWorkload::Deployment(deployment), _)
            if deployment_stalled_rollout(deployment).is_some() =>
        {
            let secs = deployment_stalled_rollout(deployment).unwrap_or_default();
            let detail = deployment
                .status
                .as_ref()
                .and_then(|status| status.conditions.as_ref())
                .and_then(|conditions| {
                    conditions
                        .iter()
                        .find(|c| c.type_ == "Progressing" && c.status != "True")
                })
                .and_then(|c| c.message.clone());
            Some(match detail {
                Some(detail) => format!(
                    "ProgressDeadlineExceeded: no progress for {secs} s ({detail})"
                ),
                None => format!("ProgressDeadlineExceeded: no progress for {secs} s"),
            })
        }
        (KubernetesWorkload::Deployment(_), RolloutWait::TimedOut { elapsed_secs }) => Some(
            format!("the rollout has not finished after {elapsed_secs} s"),
        ),
        (KubernetesWorkload::StatefulSet(_), RolloutWait::TimedOut { elapsed_secs }) => Some(
            format!(
                "the StatefulSet rollout has not finished within its {STATEFULSET_ROLLOUT_DEADLINE_SECS} s deadline ({elapsed_secs} s)"
            ),
        ),
        _ => None,
    };
    RolloutAssessment { wait, stall }
}

/// The message for a stalled rollout: names the workload, why it is stalled and, when known,
/// what the pods report (ImagePullBackOff, CrashLoopBackOff, a ReplicaFailure).
pub(crate) fn stalled_rollout_message(
    kind: &str,
    workload_name: &str,
    cause: &str,
    pod_reason: Option<&str>,
) -> String {
    match pod_reason {
        Some(reason) => format!("{kind} '{workload_name}' rollout is stalled: {cause}; {reason}"),
        None => format!("{kind} '{workload_name}' rollout is stalled: {cause}"),
    }
}

/// What the pods of a workload report while they are not ready: the first waiting container
/// reason (ImagePullBackOff, CrashLoopBackOff, ...) with the pod name.
pub(crate) fn pod_waiting_reason(
    pods: &[k8s_openapi::api::core::v1::Pod],
    now_unix: i64,
) -> Option<String> {
    pods.iter()
        .filter(|pod| pod.metadata.deletion_timestamp.is_none())
        .find_map(|pod| {
            let waiting = pod
                .status
                .as_ref()
                .and_then(|status| status.container_statuses.as_deref())
                .and_then(|statuses| {
                    statuses
                        .iter()
                        .find_map(|status| status.state.as_ref()?.waiting.as_ref())
                })
                .and_then(|waiting| waiting.reason.as_deref());
            let name = pod.metadata.name.as_deref().unwrap_or("?");
            match waiting {
                Some(reason) => Some(format!("pod {name} is waiting: {reason}")),
                None => crash_loop_reason(pod, now_unix, CRASH_LOOP_MIN_RESTARTS)
                    .map(|why| format!("pod {name} {CRASH_LOOP_MARKER}: {why}"))
                    .or_else(|| {
                        unscheduled_reason(pod).map(|why| format!("pod {name} is Pending: {why}"))
                    }),
            }
        })
}

/// A container that is not ready, has restarted repeatedly and last exited with an error: a
/// crash loop seen between back-offs (Running or Terminated), e.g. "restarted 3 times, last
/// exit code 1".
fn crash_loop_reason(
    pod: &k8s_openapi::api::core::v1::Pod,
    now_unix: i64,
    min_restarts: i32,
) -> Option<String> {
    pod.status
        .as_ref()?
        .container_statuses
        .as_deref()?
        .iter()
        .filter(|status| !status.ready && status.restart_count >= min_restarts)
        .find_map(|status| {
            let terminated = status.last_state.as_ref()?.terminated.as_ref()?;
            let code = terminated.exit_code;
            // restartCount and lastState persist for the life of the pod: only a recent crash
            // counts. A missing finish time is not a crash loop.
            let finished = terminated.finished_at.as_ref()?.0.timestamp();
            (code != 0 && now_unix - finished <= CRASH_LOOP_RECENT_SECS).then(|| {
                format!(
                    "restarted {} times, last exit code {code}",
                    status.restart_count
                )
            })
        })
}

/// The pod reason, from the pods of the new revision of a workload, that makes its rollout fail
/// now: a crash loop of at least `CRASH_LOOP_FAIL_FAST_RESTARTS` restarts, an image that cannot be
/// pulled for `START_FAIL_FAST_GRACE_SECS` after it was scheduled, or a container whose configuration is rejected.
/// Same wording as `pod_waiting_reason`, so the error reads like the one the time bound gives.
pub(crate) fn pod_fail_fast_reason(
    pods: &[k8s_openapi::api::core::v1::Pod],
    now_unix: i64,
) -> Option<String> {
    pods.iter()
        .filter(|pod| pod.metadata.deletion_timestamp.is_none())
        .find_map(|pod| {
            let name = pod.metadata.name.as_deref().unwrap_or("?");
            if let Some(why) = crash_loop_reason(pod, now_unix, CRASH_LOOP_FAIL_FAST_RESTARTS) {
                return Some(format!("pod {name} {CRASH_LOOP_MARKER}: {why}"));
            }
            // Images are pulled and configuration is read once the pod is on a node, so the
            // grace counts from when Kubernetes scheduled it (a pod may wait a long time for a
            // node first); a pod without that condition counts from its creation.
            let started = pod
                .status
                .as_ref()
                .and_then(|status| status.conditions.as_deref())
                .into_iter()
                .flatten()
                .find(|condition| condition.type_ == "PodScheduled" && condition.status == "True")
                .and_then(|condition| condition.last_transition_time.as_ref())
                .or(pod.metadata.creation_timestamp.as_ref());
            let age_secs = started
                .map(|time| now_unix - time.0.timestamp())
                .unwrap_or(0);
            let reason = pod
                .status
                .as_ref()?
                .container_statuses
                .as_deref()?
                .iter()
                .find_map(|status| status.state.as_ref()?.waiting.as_ref()?.reason.as_deref())?;
            let fails = match reason {
                "CreateContainerConfigError" | "ImagePullBackOff" | "ErrImagePull" => {
                    age_secs >= START_FAIL_FAST_GRACE_SECS
                }
                _ => false,
            };
            fails.then(|| format!("pod {name} is waiting: {reason}"))
        })
}

/// The label that tells the pods of the workload's new revision from the old ones: a
/// StatefulSet's `update_revision`, or the `pod-template-hash` of a Deployment's new ReplicaSet
/// (the one whose revision the Deployment carries). None while Kubernetes has not observed the
/// current spec, or when the revision cannot be read: then nothing fails early.
pub(crate) async fn new_revision_label(
    ctx: &ResourceControllerContext<'_>,
    namespace: &str,
    workload: &KubernetesWorkload,
    selector: &std::collections::BTreeMap<String, String>,
) -> Option<(&'static str, String)> {
    match workload {
        KubernetesWorkload::StatefulSet(statefulset) => {
            let status = statefulset.status.as_ref()?;
            (status.observed_generation.unwrap_or(0)
                >= statefulset.metadata.generation.unwrap_or(1))
            .then_some(())?;
            Some(("controller-revision-hash", status.update_revision.clone()?))
        }
        KubernetesWorkload::Deployment(deployment) => {
            let observed = deployment.status.as_ref()?.observed_generation.unwrap_or(0);
            (observed >= deployment.metadata.generation.unwrap_or(1)).then_some(())?;
            let revision = deployment
                .metadata
                .annotations
                .as_ref()?
                .get(DEPLOYMENT_REVISION_ANNOTATION)?;
            let uid = deployment.metadata.uid.as_deref();
            let client = ctx
                .service_provider
                .get_kubernetes_deployment_client(ctx.get_kubernetes_config().ok()?)
                .await
                .ok()?;
            let replica_sets = client
                .list_replicasets(namespace, Some(label_selector(selector)))
                .await
                .ok()?;
            replica_sets.items.iter().find_map(|replica_set| {
                let owned = replica_set
                    .metadata
                    .owner_references
                    .iter()
                    .flatten()
                    .any(|owner| {
                        owner.controller == Some(true)
                            && owner.kind == "Deployment"
                            && uid.is_none_or(|uid| owner.uid == uid)
                    });
                let annotations = replica_set.metadata.annotations.as_ref()?;
                (owned && annotations.get(DEPLOYMENT_REVISION_ANNOTATION) == Some(revision))
                    .then_some(())?;
                let hash = replica_set
                    .metadata
                    .labels
                    .as_ref()?
                    .get("pod-template-hash")?;
                Some(("pod-template-hash", hash.clone()))
            })
        }
        _ => None,
    }
}

const DEPLOYMENT_REVISION_ANNOTATION: &str = "deployment.kubernetes.io/revision";

/// Checks the pods of the new revision of a workload for a failure that waiting will not clear
/// (see `pod_fail_fast_reason`). Old pods never count. Best effort: a read that fails is no
/// failure.
pub(crate) async fn new_revision_fail_fast_reason(
    ctx: &ResourceControllerContext<'_>,
    namespace: &str,
    workload: Option<&KubernetesWorkload>,
    selector: &std::collections::BTreeMap<String, String>,
) -> Option<String> {
    let (key, value) = new_revision_label(ctx, namespace, workload?, selector).await?;
    let mut selector = selector.clone();
    selector.insert(key.to_string(), value);
    let client = ctx
        .service_provider
        .get_kubernetes_pod_client(ctx.get_kubernetes_config().ok()?)
        .await
        .ok()?;
    let pods = client
        .list_pods(namespace, Some(label_selector(&selector)), None)
        .await
        .ok()?;
    pod_fail_fast_reason(&pods.items, Utc::now().timestamp())
}

/// Why the scheduler has not placed a pod, from its `PodScheduled` condition, such as
/// `Unschedulable "0/10 nodes are available: Insufficient cpu"`.
fn unscheduled_reason(pod: &k8s_openapi::api::core::v1::Pod) -> Option<String> {
    let condition = pod
        .status
        .as_ref()?
        .conditions
        .as_deref()?
        .iter()
        .find(|c| c.type_ == "PodScheduled" && c.status == "False")?;
    Some(
        match (condition.reason.as_deref(), condition.message.as_deref()) {
            (Some(reason), Some(message)) => format!("{reason} \"{message}\""),
            (Some(reason), None) => reason.to_string(),
            (None, Some(message)) => format!("\"{message}\""),
            (None, None) => "not scheduled".to_string(),
        },
    )
}

/// True on the last poll of a `Stay` that allows `max_times` polls. The step then fails with
/// the workload's own state instead of the generic polling timeout.
pub(crate) fn last_poll(stay_count: Option<u32>, max_times: u32) -> bool {
    stay_count.unwrap_or(0) + 1 >= max_times
}

/// The error of a rollout wait whose whole budget is spent: not retryable, so the executor
/// fails the step now instead of waiting out another budget on each retry. It keeps the
/// `WORKLOAD_NOT_READY` code, so a manual retry still re-applies the spec. Ordinary not-ready
/// observations stay retryable.
pub(crate) fn rollout_budget_exhausted(mut error: AlienError<ErrorData>) -> AlienError<ErrorData> {
    error.retryable = false;
    error
}

/// The message of a rollout wait that ran out of time: the counts, and the first pod that is
/// not ready with its reason.
pub(crate) fn rollout_timeout_message(
    kind: &str,
    workload_name: &str,
    counts: &str,
    pod_reason: Option<&str>,
) -> String {
    match pod_reason {
        Some(reason) => format!(
            "{kind} '{workload_name}' did not finish rolling out in time: {counts}; {reason}"
        ),
        None => format!("{kind} '{workload_name}' did not finish rolling out in time: {counts}"),
    }
}

/// Best effort: a failure to list pods must not hide the drift being reported.
pub(crate) async fn workload_pod_reason(
    ctx: &ResourceControllerContext<'_>,
    namespace: &str,
    selector: &std::collections::BTreeMap<String, String>,
    workload_failure: Option<&str>,
) -> Option<String> {
    let pods = async {
        let client = ctx
            .service_provider
            .get_kubernetes_pod_client(ctx.get_kubernetes_config().ok()?)
            .await
            .ok()?;
        client
            .list_pods(namespace, Some(label_selector(selector)), None)
            .await
            .ok()
    }
    .await;
    let from_pods = pods.and_then(|pods| pod_waiting_reason(&pods.items, Utc::now().timestamp()));
    match (from_pods, workload_failure) {
        (Some(pods), Some(failure)) => Some(format!("{pods}; {failure}")),
        (Some(pods), None) => Some(pods),
        (None, Some(failure)) => Some(failure.to_string()),
        (None, None) => None,
    }
}

/// Minimum seconds between two healthy checks that count towards recovery. The executor can
/// step a resource several times in quick succession; those must not add up to 30 s of health.
pub(crate) const RECOVERY_CHECK_MIN_GAP_SECS: i64 = 10;

/// Counts consecutive healthy checks of a `RefreshFailed` resource, at least
/// `RECOVERY_CHECK_MIN_GAP_SECS` apart. Returns true once there are `RECOVERY_HEALTHY_CHECKS` in
/// a row; any unhealthy check starts the count again.
pub(crate) fn recovery_check(
    healthy_checks: &mut u32,
    last_counted_unix: &mut Option<i64>,
    healthy: bool,
    now_unix: i64,
) -> bool {
    if !healthy {
        *healthy_checks = 0;
        *last_counted_unix = None;
        return false;
    }
    if last_counted_unix
        .is_some_and(|last| now_unix.saturating_sub(last) < RECOVERY_CHECK_MIN_GAP_SECS)
    {
        return false;
    }
    *last_counted_unix = Some(now_unix);
    *healthy_checks += 1;
    if *healthy_checks >= RECOVERY_HEALTHY_CHECKS {
        *healthy_checks = 0;
        *last_counted_unix = None;
        true
    } else {
        false
    }
}

/// Consecutive polls a finished-looking rollout must stay ready before it counts as complete.
pub(crate) const READY_HOLD_POLLS: u32 = 3;
/// Seconds the ready polls must span: a container that runs for a while before it crashes
/// (no readiness probe) is ready for the whole of one up period, so the hold outlasts it.
pub(crate) const READY_HOLD_MIN_SECS: i64 = 60;

/// Whether readiness holds across the polls of a create or update wait. A container without a
/// readiness probe is ready for a moment after each start, so one ready poll proves nothing: the
/// rollout is complete only after `READY_HOLD_POLLS` ready polls spanning `READY_HOLD_MIN_SECS`,
/// with no restart of a ready pod across them. A not-ready or restarted poll starts over.
#[derive(Debug, Clone, Default, PartialEq, serde::Serialize, serde::Deserialize)]
#[serde(rename_all = "camelCase")]
pub(crate) struct ReadyHold {
    #[serde(default)]
    polls: u32,
    #[serde(default)]
    first_unix: Option<i64>,
    /// Restart count of each ready pod at the last ready poll.
    #[serde(default)]
    restarts: std::collections::BTreeMap<String, i32>,
    /// Result of the restart check made by the current refresh check, so the check that
    /// follows it in the same pass reuses it: a second look would see unchanged counts.
    #[serde(default)]
    restart_checked: Option<bool>,
}

impl ReadyHold {
    pub(crate) fn clear_restart_check(&mut self) {
        self.restart_checked = None;
    }

    /// The restart check already made in this pass, consumed once.
    pub(crate) fn take_restart_check(&mut self) -> Option<bool> {
        self.restart_checked.take()
    }

    /// Whether a ready pod's restart count is higher than at the last ready poll.
    fn restarted(&self, ready_pod_restarts: &std::collections::BTreeMap<String, i32>) -> bool {
        ready_pod_restarts
            .iter()
            .any(|(pod, count)| self.restarts.get(pod).is_some_and(|before| count > before))
    }

    pub(crate) fn reset(&mut self) {
        *self = Self::default();
    }

    /// Records a poll that found the rollout complete; `ready_pod_restarts` maps each ready pod
    /// to its container restart count. True once readiness has held.
    pub(crate) fn observe_ready(
        &mut self,
        ready_pod_restarts: std::collections::BTreeMap<String, i32>,
        now_unix: i64,
    ) -> bool {
        let restarted = self.restarted(&ready_pod_restarts);
        if restarted {
            self.polls = 0;
            self.first_unix = None;
        }
        self.restarts = ready_pod_restarts;
        self.polls += 1;
        let first = *self.first_unix.get_or_insert(now_unix);
        self.polls >= READY_HOLD_POLLS && now_unix.saturating_sub(first) >= READY_HOLD_MIN_SECS
    }
}

/// Restart counts of the ready pods in `pods`.
pub(crate) fn ready_pod_restarts(
    pods: &[k8s_openapi::api::core::v1::Pod],
) -> std::collections::BTreeMap<String, i32> {
    pods.iter()
        .filter(|pod| pod.metadata.deletion_timestamp.is_none())
        .filter(|pod| {
            pod.status
                .as_ref()
                .and_then(|status| status.conditions.as_deref())
                .is_some_and(|conditions| {
                    conditions
                        .iter()
                        .any(|c| c.type_ == "Ready" && c.status == "True")
                })
        })
        .map(|pod| {
            let restarts = pod
                .status
                .as_ref()
                .and_then(|status| status.container_statuses.as_deref())
                .map(|statuses| statuses.iter().map(|s| s.restart_count).sum())
                .unwrap_or(0);
            (pod.metadata.name.clone().unwrap_or_default(), restarts)
        })
        .collect()
}

/// For the refresh that follows a failure: true when no ready pod restarted since the last
/// check, so a pod that is ready for a moment on each restart does not count as recovered. A
/// failure to list pods is not a pass.
pub(crate) async fn recovery_restart_free(
    ctx: &ResourceControllerContext<'_>,
    hold: &mut ReadyHold,
    namespace: &str,
    selector: &std::collections::BTreeMap<String, String>,
) -> bool {
    let pods = async {
        let client = ctx
            .service_provider
            .get_kubernetes_pod_client(ctx.get_kubernetes_config().ok()?)
            .await
            .ok()?;
        client
            .list_pods(namespace, Some(label_selector(selector)), None)
            .await
            .ok()
    }
    .await;
    let Some(pods) = pods else {
        hold.restart_checked = Some(false);
        return false;
    };
    let restarts = ready_pod_restarts(&pods.items);
    let restarted = hold.restarted(&restarts);
    hold.restarts = restarts;
    hold.restart_checked = Some(!restarted);
    !restarted
}

/// Called by a wait that found the rollout complete: true once readiness holds. A failure to
/// list pods is an error, not a pass.
pub(crate) async fn readiness_holds(
    ctx: &ResourceControllerContext<'_>,
    hold: &mut ReadyHold,
    namespace: &str,
    selector: &std::collections::BTreeMap<String, String>,
) -> Result<bool> {
    let client = ctx
        .service_provider
        .get_kubernetes_pod_client(ctx.get_kubernetes_config()?)
        .await?;
    let pods = client
        .list_pods(namespace, Some(label_selector(selector)), None)
        .await
        .context(ErrorData::CloudPlatformError {
            message: format!("Failed to list pods in '{namespace}' to confirm readiness"),
            resource_id: None,
        })?;
    Ok(hold.observe_ready(ready_pod_restarts(&pods.items), hold_now_unix()))
}

/// The time of a not-ready observation. In tests every observation takes the 10 s a real
/// re-check waits, so the bound is reached in a few dozen steps. The clock is per test thread.
#[cfg(not(test))]
pub(crate) fn not_ready_now_unix() -> i64 {
    Utc::now().timestamp()
}

#[cfg(test)]
pub(crate) fn not_ready_now_unix() -> i64 {
    thread_local! {
        static TICKS: std::cell::Cell<i64> = const { std::cell::Cell::new(0) };
    }
    TICKS.with(|ticks| {
        ticks.set(ticks.get() + 10);
        Utc::now().timestamp() + ticks.get()
    })
}

#[cfg(not(test))]
fn hold_now_unix() -> i64 {
    Utc::now().timestamp()
}

/// In tests every poll advances the clock by 30 s, so the 60 s hold is reached after a few
/// polls without waiting. The clock is per test thread.
#[cfg(test)]
fn hold_now_unix() -> i64 {
    thread_local! {
        static TICKS: std::cell::Cell<i64> = const { std::cell::Cell::new(0) };
    }
    TICKS.with(|ticks| {
        ticks.set(ticks.get() + 30);
        Utc::now().timestamp() + ticks.get()
    })
}

pub(crate) fn deployment_rollout_complete(
    deployment: &Deployment,
    desired_replicas: i32,
    expected_generation: Option<i64>,
) -> bool {
    let (Some(generation), Some(status)) = (deployment.metadata.generation, &deployment.status)
    else {
        return false;
    };

    // Ready replicas can still belong to the old ReplicaSet after an update.
    Some(generation) == expected_generation
        && status
            .observed_generation
            .is_some_and(|observed| observed >= generation)
        // Kubernetes omits replica counters when a Deployment is scaled to
        // zero. An observed generation is enough to complete that rollout.
        && status.updated_replicas.unwrap_or(0) == desired_replicas
        && status.replicas.unwrap_or(0) == desired_replicas
        && status.available_replicas.unwrap_or(0) >= desired_replicas
        && status.ready_replicas.unwrap_or(0) >= desired_replicas
}

pub(crate) fn statefulset_has_ready_replicas(statefulset: &StatefulSet) -> bool {
    let Some(status) = &statefulset.status else {
        return false;
    };
    let desired = statefulset
        .spec
        .as_ref()
        .and_then(|spec| spec.replicas)
        .unwrap_or(1);
    if desired == 0 {
        status.observed_generation.unwrap_or(0) >= statefulset.metadata.generation.unwrap_or(1)
            && status.ready_replicas.unwrap_or(0) == 0
            && status.replicas == 0
    } else {
        let ready = status.ready_replicas.unwrap_or(0);
        ready > 0
            && (ready >= status.replicas
                || status.observed_generation.unwrap_or(0)
                    < statefulset.metadata.generation.unwrap_or(1)
                || status.updated_replicas.unwrap_or(0) < desired
                || status.replicas != desired)
    }
}

pub struct KubernetesWorkloadHeartbeatInput {
    pub deployment_id: Option<String>,
    pub resource_id: String,
    pub resource_type: ResourceType,
    pub data_kind: KubernetesWorkloadDataKind,
    pub command_supported: bool,
    pub namespace: String,
    pub workload_name: String,
    pub workload_kind: KubernetesWorkloadKind,
    pub workload: KubernetesWorkload,
    pub label_selector: String,
}

impl From<&KubernetesWorkloadHeartbeatInput> for KubernetesWorkloadReadInput {
    fn from(input: &KubernetesWorkloadHeartbeatInput) -> Self {
        Self {
            data_kind: input.data_kind,
            command_supported: input.command_supported,
            namespace: input.namespace.clone(),
            workload_name: input.workload_name.clone(),
            workload_kind: input.workload_kind,
            workload: input.workload.clone(),
            label_selector: input.label_selector.clone(),
        }
    }
}

pub async fn emit_kubernetes_workload_heartbeat(
    ctx: &ResourceControllerContext<'_>,
    input: KubernetesWorkloadHeartbeatInput,
) -> Result<()> {
    let kubernetes_config = ctx.get_kubernetes_config()?;
    let pod_client = ctx
        .service_provider
        .get_kubernetes_pod_client(kubernetes_config)
        .await?;
    let event_client = ctx
        .service_provider
        .get_kubernetes_event_client(kubernetes_config)
        .await?;
    let metrics_client = ctx
        .service_provider
        .get_kubernetes_metrics_client(kubernetes_config)
        .await?;

    let read_input = KubernetesWorkloadReadInput::from(&input);
    let data = read_kubernetes_workload(&pod_client, &event_client, &metrics_client, &read_input)
        .await
        .context(ErrorData::CloudPlatformError {
            message: format!(
                "Failed to collect Kubernetes workload heartbeat for '{}'",
                input.workload_name
            ),
            resource_id: Some(input.resource_id.clone()),
        })?;

    ctx.emit_heartbeat(ResourceHeartbeat {
        deployment_id: input.deployment_id,
        resource_id: input.resource_id,
        resource_type: input.resource_type,
        controller_platform: Platform::Kubernetes,
        backend: HeartbeatBackend::Kubernetes,
        observed_at: Utc::now(),
        data,
        raw: vec![],
    });

    Ok(())
}

#[cfg(test)]
mod tests {
    fn pods(restarts: &[(&str, i32)]) -> std::collections::BTreeMap<String, i32> {
        restarts.iter().map(|(n, r)| (n.to_string(), *r)).collect()
    }

    #[test]
    fn readiness_holds_after_three_polls_spanning_a_minute() {
        let mut hold = ReadyHold::default();
        assert!(!hold.observe_ready(pods(&[("a", 0)]), 1_000));
        assert!(!hold.observe_ready(pods(&[("a", 0)]), 1_030));
        assert!(hold.observe_ready(pods(&[("a", 0)]), 1_060));
    }

    #[test]
    fn three_polls_in_quick_succession_do_not_hold() {
        let mut hold = ReadyHold::default();
        for _ in 0..5 {
            assert!(!hold.observe_ready(pods(&[("a", 0)]), 1_000));
        }
        assert!(hold.observe_ready(pods(&[("a", 0)]), 1_060));
    }

    #[test]
    fn a_restart_of_a_ready_pod_starts_the_hold_again() {
        let mut hold = ReadyHold::default();
        assert!(!hold.observe_ready(pods(&[("a", 7)]), 1_000));
        assert!(!hold.observe_ready(pods(&[("a", 7)]), 1_030));
        // Ready again after one more restart: the count starts over.
        assert!(!hold.observe_ready(pods(&[("a", 8)]), 1_060));
        assert!(!hold.observe_ready(pods(&[("a", 8)]), 1_090));
        assert!(hold.observe_ready(pods(&[("a", 8)]), 1_120));
    }

    #[test]
    fn a_pod_that_is_ready_for_twelve_seconds_per_cycle_never_holds() {
        // Up for 12 s, polled every 5 s, then it exits and restarts: ready, not ready, ready...
        let mut hold = ReadyHold::default();
        let mut now = 1_000;
        for restarts in 0..40 {
            for _ in 0..3 {
                assert!(!hold.observe_ready(pods(&[("a", restarts)]), now));
                now += 5;
            }
            hold.reset();
            now += 20;
        }
    }

    #[test]
    fn a_not_ready_poll_resets_the_hold() {
        let mut hold = ReadyHold::default();
        assert!(!hold.observe_ready(pods(&[("a", 0)]), 1_000));
        assert!(!hold.observe_ready(pods(&[("a", 0)]), 1_030));
        hold.reset();
        assert!(!hold.observe_ready(pods(&[("a", 0)]), 1_060));
    }

    #[test]
    fn a_replaced_pod_is_not_a_restart() {
        let mut hold = ReadyHold::default();
        assert!(!hold.observe_ready(pods(&[("old", 3)]), 1_000));
        assert!(!hold.observe_ready(pods(&[("new", 0)]), 1_030));
        assert!(hold.observe_ready(pods(&[("new", 0)]), 1_060));
    }

    #[test]
    fn a_node_that_joins_and_is_ready_within_the_bound_never_fails() {
        // Not ready for 30 s while the image pulls, then ready: stays Running.
        let mut watch = NotReadyObservations::default();
        assert!(!watch.observe(1_000));
        assert!(!watch.observe(1_030));
        watch.clear();
        // The next not-ready read starts a new bound; it is not final at once.
        assert!(!watch.observe(2_000));
    }

    #[test]
    fn not_ready_for_the_whole_bound_is_final() {
        let mut watch = NotReadyObservations::default();
        assert!(!watch.observe(1_000));
        assert!(!watch.observe(1_000 + REFRESH_NOT_READY_BOUND_SECS - 1));
        assert!(watch.observe(1_000 + REFRESH_NOT_READY_BOUND_SECS));
    }

    #[test]
    fn the_outcome_waits_inside_the_bound_and_is_final_at_it() {
        let make = || {
            alien_error::AlienError::new(ErrorData::WorkloadNotReady {
                resource_id: "x".into(),
                message: "none ready".into(),
            })
        };
        let mut watch = NotReadyObservations::default();
        assert!(matches!(watch.outcome(make(), false, 1_000), Ok(_)));
        assert!(matches!(watch.outcome(make(), false, 1_100), Ok(_)));
        let last = watch
            .outcome(make(), false, 1_000 + REFRESH_NOT_READY_BOUND_SECS)
            .unwrap_err();
        assert!(!last.retryable);
        assert_eq!(last.code, "WORKLOAD_NOT_READY");
        // A refresh-failed resource being re-checked is neither counted nor final.
        let mut watch = NotReadyObservations::default();
        for now in 0..10 {
            assert!(
                watch
                    .outcome(make(), true, now * 1_000)
                    .unwrap_err()
                    .retryable
            );
        }
    }

    #[test]
    fn an_unchanged_update_that_times_out_is_rechecked_unless_it_crash_loops() {
        assert!(unchanged_update_rechecks(true, None));
        assert!(unchanged_update_rechecks(
            true,
            Some("pod x is Pending: Unschedulable \"0/3 nodes are available\"")
        ));
        assert!(unchanged_update_rechecks(
            true,
            Some("pod x is Pending: ContainerCreating")
        ));
        for reason in [
            "CrashLoopBackOff",
            "ImagePullBackOff",
            "ErrImagePull",
            "CreateContainerConfigError",
        ] {
            assert!(!unchanged_update_rechecks(
                true,
                Some(&format!("pod x is Waiting: {reason}"))
            ));
        }
        // A changed template keeps the update failure.
        assert!(!unchanged_update_rechecks(false, None));
    }

    #[test]
    fn the_wait_state_serializes_in_camel_case() {
        let value = serde_json::to_value(NotReadyObservations::default()).unwrap();
        assert!(value.get("sinceUnix").is_some());
        let hold = serde_json::to_value(ReadyHold::default()).unwrap();
        assert!(hold.get("firstUnix").is_some() && hold.get("polls").is_some());
    }

    #[test]
    fn an_update_that_changed_nothing_waits_the_short_bound() {
        assert_eq!(update_wait_max_polls(true), UNCHANGED_REAPPLY_MAX_POLLS);
        assert_eq!(
            update_wait_max_polls(false),
            KUBERNETES_WORKLOAD_READY_MAX_POLLS
        );
        assert_eq!(UNCHANGED_REAPPLY_MAX_POLLS * 5, 120);
    }

    use super::*;
    use k8s_openapi::api::apps::v1::{
        DeploymentCondition, DeploymentSpec, DeploymentStatus, StatefulSetSpec, StatefulSetStatus,
    };
    use k8s_openapi::apimachinery::pkg::apis::meta::v1::ObjectMeta;

    #[test]
    fn steady_partial_failure_is_unhealthy() {
        let deployment: Deployment = serde_json::from_value(serde_json::json!({
            "metadata": {"generation": 4},
            "spec": {"replicas": 3, "selector": {}, "template": {}},
            "status": {"observedGeneration": 4, "replicas": 3, "readyReplicas": 1,
                "updatedReplicas": 3, "unavailableReplicas": 2}
        }))
        .unwrap();
        assert!(!deployment_has_ready_replicas(&deployment));
        let statefulset: StatefulSet = serde_json::from_value(serde_json::json!({
            "metadata": {"generation": 4},
            "spec": {"replicas": 3, "selector": {}, "template": {}, "serviceName": "app"},
            "status": {"observedGeneration": 4, "replicas": 3, "readyReplicas": 1,
                "updatedReplicas": 3}
        }))
        .unwrap();
        assert!(!statefulset_has_ready_replicas(&statefulset));
    }

    #[test]
    fn completed_replicaset_with_partial_readiness_is_unhealthy() {
        // A real scale-up retains NewReplicaSetAvailable while Available is false.
        let deployment: Deployment = serde_json::from_str(
            r#"{
  "metadata": {
    "generation": 6
  },
  "spec": {
    "replicas": 4,
    "minReadySeconds": 60,
    "selector": {},
    "template": {}
  },
  "status": {
    "availableReplicas": 1,
    "conditions": [
      {
        "lastTransitionTime": "2026-10-26T09:27:24Z",
        "lastUpdateTime": "2026-10-26T09:44:18Z",
        "message": "ReplicaSet \"app-69d8576d88\" has successfully progressed.",
        "reason": "NewReplicaSetAvailable",
        "status": "True",
        "type": "Progressing"
      },
      {
        "lastTransitionTime": "2026-10-26T09:50:11Z",
        "lastUpdateTime": "2026-10-26T09:50:11Z",
        "message": "Deployment does not have minimum availability.",
        "reason": "MinimumReplicasUnavailable",
        "status": "False",
        "type": "Available"
      }
    ],
    "observedGeneration": 6,
    "readyReplicas": 1,
    "replicas": 4,
    "unavailableReplicas": 3,
    "updatedReplicas": 4
  }
}"#,
        )
        .unwrap();
        assert!(!deployment_has_ready_replicas(&deployment));
        assert!(!deployment_rollout_complete(&deployment, 4, Some(6)));
    }

    #[test]
    fn statefulset_scale_up_keeps_serving() {
        let statefulset: StatefulSet = serde_json::from_value(serde_json::json!({
            "metadata": {"generation": 2},
            "spec": {"replicas": 3, "selector": {}, "template": {}, "serviceName": "app"},
            "status": {"observedGeneration": 2, "replicas": 3, "readyReplicas": 1,
                "currentRevision": "revision", "updateRevision": "revision"}
        }))
        .unwrap();
        assert!(statefulset_has_ready_replicas(&statefulset));
    }

    #[test]
    fn serving_replicas_remain_healthy_during_rollout_and_scale_up() {
        let mut deployment: Deployment = serde_json::from_value(serde_json::json!({
            "metadata": {"generation": 4},
            "spec": {"replicas": 2, "selector": {}, "template": {}},
            "status": {"observedGeneration": 3, "replicas": 2, "readyReplicas": 2,
                "availableReplicas": 2, "updatedReplicas": 2,
                "conditions": [{"type": "Available", "status": "True"},
                    {"type": "Progressing", "status": "True", "reason": "ReplicaSetUpdated"}]}
        }))
        .unwrap();
        assert!(deployment_has_ready_replicas(&deployment));
        assert!(!deployment_rollout_complete(&deployment, 2, Some(4)));
        let status = deployment.status.as_mut().unwrap();
        status.observed_generation = Some(4);
        status.replicas = Some(3);
        status.updated_replicas = Some(1);
        status.unavailable_replicas = Some(1);
        assert!(deployment_has_ready_replicas(&deployment));
        assert!(!deployment_rollout_complete(&deployment, 2, Some(4)));
        deployment.spec.as_mut().unwrap().replicas = Some(4);
        deployment
            .status
            .as_mut()
            .unwrap()
            .conditions
            .as_mut()
            .unwrap()[0]
            .status = "False".into();
        assert!(deployment_has_ready_replicas(&deployment));
        deployment.status.as_mut().unwrap().ready_replicas = None;
        assert!(!deployment_has_ready_replicas(&deployment));
    }

    #[test]
    fn omitted_zero_ready_replicas_are_unhealthy_and_recover() {
        let mut deployment = Deployment {
            metadata: ObjectMeta {
                generation: Some(3),
                ..Default::default()
            },
            spec: Some(DeploymentSpec {
                replicas: Some(1),
                ..Default::default()
            }),
            status: Some(DeploymentStatus {
                observed_generation: Some(3),
                replicas: Some(1),
                unavailable_replicas: Some(1),
                conditions: Some(vec![DeploymentCondition {
                    type_: "Available".into(),
                    status: "False".into(),
                    ..Default::default()
                }]),
                ..Default::default()
            }),
        };
        assert!(!deployment_has_ready_replicas(&deployment));
        let status = deployment.status.as_mut().unwrap();
        status.ready_replicas = Some(1);
        status.unavailable_replicas = None;
        // Available=False can persist while ready replicas pass minReadySeconds.
        assert!(deployment_has_ready_replicas(&deployment));
        deployment
            .status
            .as_mut()
            .unwrap()
            .conditions
            .as_mut()
            .unwrap()[0]
            .status = "True".into();
        assert!(deployment_has_ready_replicas(&deployment));
        deployment.status.as_mut().unwrap().observed_generation = Some(2);
        assert!(deployment_has_ready_replicas(&deployment));
        deployment.status = None;
        assert!(!deployment_has_ready_replicas(&deployment));
    }

    #[test]
    fn rollout_does_not_accept_ready_replicas_from_the_previous_generation() {
        let mut deployment = Deployment {
            metadata: ObjectMeta {
                generation: Some(3),
                ..Default::default()
            },
            spec: Some(DeploymentSpec {
                replicas: Some(1),
                ..Default::default()
            }),
            status: Some(DeploymentStatus {
                observed_generation: Some(2),
                replicas: Some(1),
                ready_replicas: Some(1),
                updated_replicas: Some(1),
                available_replicas: Some(1),
                ..Default::default()
            }),
        };
        assert!(!deployment_rollout_complete(&deployment, 1, Some(3)));
        deployment.status.as_mut().unwrap().observed_generation = Some(3);
        deployment.status.as_mut().unwrap().updated_replicas = None;
        assert!(!deployment_rollout_complete(&deployment, 1, Some(3)));
        deployment.status.as_mut().unwrap().updated_replicas = Some(1);
        deployment.status.as_mut().unwrap().replicas = Some(2);
        assert!(!deployment_rollout_complete(&deployment, 1, Some(3)));
        deployment.status.as_mut().unwrap().replicas = Some(1);
        deployment.status.as_mut().unwrap().ready_replicas = None;
        assert!(!deployment_rollout_complete(&deployment, 1, Some(3)));
        deployment.status.as_mut().unwrap().ready_replicas = Some(1);
        assert!(deployment_rollout_complete(&deployment, 1, Some(3)));
        assert!(!deployment_rollout_complete(&deployment, 1, Some(2)));
    }

    #[test]
    fn observed_scale_to_zero_accepts_omitted_counters() {
        let mut deployment = Deployment {
            metadata: ObjectMeta {
                generation: Some(3),
                ..Default::default()
            },
            spec: Some(DeploymentSpec {
                replicas: Some(0),
                ..Default::default()
            }),
            status: Some(DeploymentStatus {
                observed_generation: Some(3),
                ..Default::default()
            }),
        };
        assert!(deployment_has_ready_replicas(&deployment));
        deployment.status.as_mut().unwrap().observed_generation = None;
        assert!(!deployment_has_ready_replicas(&deployment));
        deployment.status.as_mut().unwrap().observed_generation = Some(2);
        assert!(!deployment_has_ready_replicas(&deployment));
        deployment.status.as_mut().unwrap().observed_generation = Some(3);
        deployment.status.as_mut().unwrap().ready_replicas = Some(1);
        deployment.status.as_mut().unwrap().replicas = Some(1);
        assert!(!deployment_has_ready_replicas(&deployment));
        let mut statefulset = StatefulSet {
            metadata: ObjectMeta {
                generation: Some(3),
                ..Default::default()
            },
            spec: Some(StatefulSetSpec {
                replicas: Some(1),
                ..Default::default()
            }),
            status: Some(StatefulSetStatus {
                observed_generation: Some(3),
                replicas: 1,
                ..Default::default()
            }),
        };
        assert!(!statefulset_has_ready_replicas(&statefulset));
        statefulset.status.as_mut().unwrap().ready_replicas = Some(1);
        assert!(statefulset_has_ready_replicas(&statefulset));
        statefulset.spec.as_mut().unwrap().replicas = Some(0);
        statefulset.status.as_mut().unwrap().ready_replicas = None;
        statefulset.status.as_mut().unwrap().replicas = 0;
        assert!(statefulset_has_ready_replicas(&statefulset));
        statefulset.status = None;
        assert!(!statefulset_has_ready_replicas(&statefulset));
    }

    #[test]
    fn rollout_time_bound_counts_from_the_first_sighting_of_each_revision() {
        let probe = |key: &str| {
            Some(RolloutProbe {
                key: key.into(),
                deadline_secs: 600,
            })
        };
        let mut watch = None;
        assert_eq!(
            track_rollout(&mut watch, probe("a"), false, 1000),
            RolloutWait::Wait
        );
        assert_eq!(
            track_rollout(&mut watch, probe("a"), false, 1599),
            RolloutWait::Wait
        );
        assert_eq!(
            track_rollout(&mut watch, probe("a"), false, 1600),
            RolloutWait::TimedOut { elapsed_secs: 600 }
        );
        // A new revision starts over.
        assert_eq!(
            track_rollout(&mut watch, probe("b"), false, 1700),
            RolloutWait::Wait
        );
        // A finished, ready rollout forgets the watch after the completion window.
        for now in [1800, 1810, 1820] {
            assert_eq!(
                track_rollout(&mut watch, None, true, now),
                RolloutWait::NotRolling
            );
        }
        assert!(watch.is_none());
    }

    fn flapping_deployment(ready: i32) -> KubernetesWorkload {
        KubernetesWorkload::Deployment(
            serde_json::from_value(serde_json::json!({
                "metadata": {"generation": 5},
                "spec": {"replicas": 3, "progressDeadlineSeconds": 600, "selector": {}, "template": {}},
                "status": {"observedGeneration": 5, "replicas": 4, "updatedReplicas": 2, "readyReplicas": ready,
                    "conditions": [{"type": "Progressing", "status": "True", "reason": "ReplicaSetUpdated"}]}
            }))
            .unwrap(),
        )
    }

    #[test]
    fn pods_that_flap_ready_and_unready_do_not_restart_the_time_bound() {
        let mut watch = None;
        let mut now = 1000;
        // The rollout never finishes; ready replicas go 3 -> 1 -> 3 -> 1 for longer than the bound.
        for ready in [1, 3, 1, 3].iter().cycle().take(80) {
            let assessment = assess_rollout(&mut watch, &flapping_deployment(*ready), now);
            if now - 1000 >= 600 {
                assert!(
                    assessment.stall.is_some(),
                    "flapping past the bound is drift at {now}"
                );
            } else {
                assert!(assessment.stall.is_none());
            }
            now += 10;
        }
        assert!(now - 1000 > 600);
    }

    #[test]
    fn the_watch_ends_only_after_a_continuous_complete_window() {
        let probe = Some(RolloutProbe {
            key: "a".into(),
            deadline_secs: 600,
        });
        let mut watch = None;
        track_rollout(&mut watch, probe.clone(), false, 1000);
        // Complete for 10 s, then unfinished again: the watch and its first sighting stay.
        track_rollout(&mut watch, None, true, 1100);
        track_rollout(&mut watch, None, true, 1110);
        assert!(watch.is_some());
        assert_eq!(
            track_rollout(&mut watch, probe, false, 1120),
            RolloutWait::Wait
        );
        assert_eq!(watch.as_ref().unwrap().first_seen_unix, 1000);
        // Complete for the whole window: forgotten.
        track_rollout(&mut watch, None, true, 1200);
        track_rollout(&mut watch, None, true, 1210);
        assert!(watch.is_some());
        track_rollout(&mut watch, None, true, 1220);
        assert!(watch.is_none());
    }

    #[test]
    fn a_watch_written_before_the_completion_window_existed_still_loads() {
        let watch: RolloutWatch =
            serde_json::from_str(r#"{"key":"generation-3","first_seen_unix":1000}"#).unwrap();
        assert_eq!(watch.complete_since_unix, None);
        // Absent fields are not written back, so an older release reads what a newer one wrote.
        let written = serde_json::to_value(&watch).unwrap();
        assert!(written.get("complete_since_unix").is_none());
    }

    #[test]
    fn a_stalled_message_names_the_workload_cause_and_pod_reason() {
        let message = stalled_rollout_message(
            "Deployment",
            "gateway",
            "ProgressDeadlineExceeded: no progress for 600 s; 1 of 3 replicas ready",
            Some("pod gateway-1 is waiting: ImagePullBackOff"),
        );
        for part in ["gateway", "ProgressDeadlineExceeded", "ImagePullBackOff"] {
            assert!(message.contains(part), "{message}");
        }
    }

    #[test]
    fn a_pod_the_scheduler_cannot_place_is_reported_with_its_condition_message() {
        let pods: Vec<k8s_openapi::api::core::v1::Pod> =
            serde_json::from_value(serde_json::json!([
                {"metadata":{"name":"agent-ok"},"status":{"phase":"Running"}},
                {"metadata":{"name":"agent-x7k2p"},"status":{"phase":"Pending","conditions":[
                    {"type":"PodScheduled","status":"False","reason":"Unschedulable",
                     "message":"0/10 nodes are available: Insufficient cpu"}]}}
            ]))
            .unwrap();
        assert_eq!(
            pod_waiting_reason(&pods, Utc::now().timestamp()).as_deref(),
            Some("pod agent-x7k2p is Pending: Unschedulable \"0/10 nodes are available: Insufficient cpu\"")
        );
    }

    #[test]
    fn a_pod_polled_while_running_between_crashes_is_a_crash_loop() {
        let now = 1_800_000_000_i64;
        let at = |ago: i64| {
            k8s_openapi::chrono::DateTime::from_timestamp(now - ago, 0)
                .unwrap()
                .to_rfc3339()
        };
        let pods_with = |restarts: i32, code: i32, ready: bool, finished: Option<String>| {
            let mut terminated = serde_json::json!({"exitCode": code});
            if let Some(finished) = finished {
                terminated["finishedAt"] = serde_json::json!(finished);
            }
            let pods: Vec<k8s_openapi::api::core::v1::Pod> =
                serde_json::from_value(serde_json::json!([
                    {"metadata":{"name":"web-x"},"status":{"phase":"Running","containerStatuses":[
                        {"name":"web","image":"i","imageID":"","ready":ready,"restartCount":restarts,
                         "state":{"running":{}},
                         "lastState":{"terminated":terminated}}]}}
                ]))
                .unwrap();
            pods
        };
        // A crash 30 s ago is a crash loop.
        let reason = pod_waiting_reason(&pods_with(3, 1, false, Some(at(30))), now).unwrap();
        assert_eq!(
            reason,
            "pod web-x is crash-looping: restarted 3 times, last exit code 1"
        );
        assert!(!unchanged_update_rechecks(true, Some(&reason)));
        // A crash 2 h ago, a missing finish time, one restart, a clean exit, or a ready
        // container is not a crash loop.
        for pods in [
            pods_with(3, 1, false, Some(at(7200))),
            pods_with(3, 1, false, None),
            pods_with(1, 1, false, Some(at(30))),
            pods_with(3, 0, false, Some(at(30))),
            pods_with(3, 1, true, Some(at(30))),
        ] {
            assert_eq!(pod_waiting_reason(&pods, now), None);
        }
    }

    #[test]
    fn the_last_poll_is_the_one_that_would_have_timed_out() {
        assert!(!last_poll(None, 3));
        assert!(!last_poll(Some(1), 3));
        assert!(last_poll(Some(2), 3));
    }

    #[test]
    fn a_rollout_timeout_message_carries_the_counts_and_the_pod_reason() {
        let message = rollout_timeout_message(
            "DaemonSet",
            "agent",
            "desired 10, updated 6, available 6",
            Some("pod agent-1 is Pending: Unschedulable"),
        );
        assert_eq!(
            message,
            "DaemonSet 'agent' did not finish rolling out in time: desired 10, updated 6, available 6; pod agent-1 is Pending: Unschedulable"
        );
    }

    #[test]
    fn rollout_probe_uses_the_deployment_deadline_and_a_fixed_one_for_statefulsets() {
        let deployment: Deployment = serde_json::from_value(serde_json::json!({
            "metadata": {"generation": 5},
            "spec": {"replicas": 2, "progressDeadlineSeconds": 120, "selector": {}, "template": {}},
            "status": {"observedGeneration": 5, "replicas": 2, "updatedReplicas": 2, "readyReplicas": 1,
                "conditions": [{"type": "Progressing", "status": "True", "reason": "ReplicaSetUpdated"}]}
        }))
        .unwrap();
        assert_eq!(deployment_rollout(&deployment).unwrap().deadline_secs, 120);
        // Kubernetes ended the rollout: no longer waited for.
        let mut stuck = deployment.clone();
        stuck.status.as_mut().unwrap().conditions = Some(vec![DeploymentCondition {
            type_: "Progressing".into(),
            status: "False".into(),
            reason: Some("ProgressDeadlineExceeded".into()),
            ..Default::default()
        }]);
        stuck.status.as_mut().unwrap().updated_replicas = Some(1);
        assert!(deployment_rollout(&stuck).is_none());
        let statefulset: StatefulSet = serde_json::from_value(serde_json::json!({
            "metadata": {"generation": 2},
            "spec": {"replicas": 2, "selector": {}, "template": {}, "serviceName": "app"},
            "status": {"observedGeneration": 2, "replicas": 2, "updatedReplicas": 1, "readyReplicas": 1,
                "currentRevision": "app-1", "updateRevision": "app-2"}
        }))
        .unwrap();
        let probe = statefulset_rollout(&statefulset).unwrap();
        assert_eq!(probe.deadline_secs, STATEFULSET_ROLLOUT_DEADLINE_SECS);
        assert!(probe.key.ends_with("app-2"));
    }

    #[test]
    fn recovery_needs_consecutive_healthy_checks_spaced_apart() {
        let (mut count, mut last) = (0, None);
        let mut now = 1_000;
        assert!(!recovery_check(&mut count, &mut last, true, now));
        now += 10;
        assert!(!recovery_check(&mut count, &mut last, true, now));
        now += 10;
        assert!(!recovery_check(&mut count, &mut last, false, now));
        assert_eq!((count, last), (0, None));
        for _ in 0..RECOVERY_HEALTHY_CHECKS - 1 {
            now += 10;
            assert!(!recovery_check(&mut count, &mut last, true, now));
        }
        now += 10;
        assert!(recovery_check(&mut count, &mut last, true, now));
        assert_eq!(count, 0);
    }

    #[test]
    fn recovery_checks_in_quick_succession_count_once() {
        let (mut count, mut last) = (0, None);
        for _ in 0..10 {
            assert!(!recovery_check(&mut count, &mut last, true, 5_000));
        }
        assert_eq!(count, 1);
        assert!(!recovery_check(&mut count, &mut last, true, 5_009));
        assert_eq!(count, 1);
        assert!(!recovery_check(&mut count, &mut last, true, 5_010));
        assert_eq!(count, 2);
        assert!(recovery_check(&mut count, &mut last, true, 5_020));
    }

    #[test]
    fn a_stale_progress_deadline_condition_from_the_previous_generation_is_ignored() {
        let deployment: Deployment = serde_json::from_value(serde_json::json!({
            "metadata": {"generation": 6},
            "spec": {"replicas": 2, "selector": {}, "template": {}},
            "status": {"observedGeneration": 5, "replicas": 2, "updatedReplicas": 0, "readyReplicas": 0,
                "conditions": [{"type": "Progressing", "status": "False", "reason": "ProgressDeadlineExceeded"}]}
        }))
        .unwrap();
        assert!(deployment_stalled_rollout(&deployment).is_none());
        assert!(deployment_rollout(&deployment).is_some());
        let mut observed = deployment.clone();
        observed.status.as_mut().unwrap().observed_generation = Some(6);
        assert!(deployment_stalled_rollout(&observed).is_some());
    }

    /// Reads Deployment objects captured from a real cluster (`kubectl get deploy -o json`).
    ///
    /// `ALIEN_ROLLOUT_SNAPSHOTS=<dir with rollout-*.json, settled.json, steady-failure.json>`
    #[test]
    #[ignore = "needs snapshots captured from a real cluster"]
    fn real_cluster_snapshots_are_classified_as_rollout_or_drift() {
        let dir = std::path::PathBuf::from(std::env::var("ALIEN_ROLLOUT_SNAPSHOTS").unwrap());
        let read = |name: &str| -> Deployment {
            serde_json::from_slice(&std::fs::read(dir.join(name)).unwrap()).unwrap()
        };
        let mut mid_rollout_partly_ready = 0;
        for entry in std::fs::read_dir(&dir).unwrap() {
            let name = entry.unwrap().file_name().into_string().unwrap();
            if !name.starts_with("rollout-") {
                continue;
            }
            let deployment = read(&name);
            let status = deployment.status.as_ref().unwrap();
            println!(
                "{name}: replicas={:?} updated={:?} ready={:?} healthy={} rolling_out={}",
                status.replicas,
                status.updated_replicas,
                status.ready_replicas,
                deployment_has_ready_replicas(&deployment),
                deployment_rollout_in_progress(&deployment)
            );
            // Nothing captured during the rollout is drift.
            assert!(
                deployment_has_ready_replicas(&deployment)
                    || deployment_rollout_in_progress(&deployment),
                "{name}"
            );
            if !deployment_has_ready_replicas(&deployment) || status.ready_replicas == Some(1) {
                mid_rollout_partly_ready += 1;
            }
        }
        assert!(
            mid_rollout_partly_ready > 0,
            "the capture caught a partly ready rollout"
        );
        let settled = read("settled.json");
        assert!(deployment_has_ready_replicas(&settled));
        assert!(!deployment_rollout_in_progress(&settled));
        let failing = read("steady-failure.json");
        assert!(!deployment_has_ready_replicas(&failing));
        assert!(
            !deployment_rollout_in_progress(&failing),
            "a steady failure is drift"
        );
    }
}
