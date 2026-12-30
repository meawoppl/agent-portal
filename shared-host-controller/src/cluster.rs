//! Reading worker pods from the cluster and applying a [`Plan`].

use std::collections::{HashMap, HashSet};

use anyhow::{Context, Result};
use k8s_openapi::api::core::v1::{PersistentVolumeClaim, Pod, Secret};
use k8s_openapi::apimachinery::pkg::apis::meta::v1::{ObjectMeta, OwnerReference};
use kube::api::{DeleteParams, ListParams, Patch, PatchParams, PostParams};
use kube::{Api, Client};
use tracing::{info, warn};
use uuid::Uuid;

use crate::api::SharedWorkerSpec;
use crate::pods::{
    self, WorkerTemplate, LABEL_COMPONENT, LABEL_GENERATION, LABEL_MANAGED_BY, LABEL_SESSION,
    MANAGED_BY,
};
use crate::reconcile::{ObservedPod, PodState};

/// Container waiting reasons that will not clear on their own. A pod stuck
/// on one is treated as a failed start rather than left pending forever.
const STUCK_START_REASONS: &[&str] = &[
    "ImagePullBackOff",
    "ErrImageNeverPull",
    "InvalidImageName",
    "CreateContainerConfigError",
    "CreateContainerError",
];

/// The controller's view of its worker namespace.
pub struct Cluster {
    pods: Api<Pod>,
    secrets: Api<Secret>,
    claims: Api<PersistentVolumeClaim>,
}

fn worker_selector() -> String {
    format!("{LABEL_MANAGED_BY}={MANAGED_BY},{LABEL_COMPONENT}=worker")
}

impl Cluster {
    pub fn new(client: Client, namespace: &str) -> Self {
        Self {
            pods: Api::namespaced(client.clone(), namespace),
            secrets: Api::namespaced(client.clone(), namespace),
            claims: Api::namespaced(client, namespace),
        }
    }

    /// Every worker pod this controller owns.
    pub async fn observe(&self) -> Result<Vec<ObservedPod>> {
        let pods = self
            .pods
            .list(&ListParams::default().labels(&worker_selector()))
            .await
            .context("listing worker pods")?;
        Ok(pods.items.iter().filter_map(observe_pod).collect())
    }

    /// Ensure the owner's workspace exists. Workspaces are never deleted by
    /// the controller: they hold the user's files.
    async fn ensure_workspace(&self, template: &WorkerTemplate, user_id: Uuid) -> Result<()> {
        let name = pods::workspace_name(user_id);
        if self
            .claims
            .get_opt(&name)
            .await
            .context("reading workspace")?
            .is_some()
        {
            return Ok(());
        }
        match self
            .claims
            .create(
                &PostParams::default(),
                &pods::workspace_claim(template, user_id),
            )
            .await
        {
            Ok(_) => {
                info!(%user_id, "created workspace {name}");
                Ok(())
            }
            Err(kube::Error::Api(error)) if error.code == 409 => Ok(()),
            Err(error) => Err(error).context("creating workspace"),
        }
    }

    /// The credential this worker generation claims with. The first attempt
    /// stores a fresh candidate in a create-only Secret; every retry (after a
    /// lost claim response, a failed pod create or a controller restart)
    /// reads that same candidate back, so the claim stays idempotent.
    pub async fn candidate_credential(&self, spec: &SharedWorkerSpec) -> Result<String> {
        let name = pods::pod_name(spec.session_id, spec.generation);
        let candidate = pods::new_worker_token();
        match self
            .secrets
            .create(
                &PostParams::default(),
                &pods::token_secret(spec, &candidate),
            )
            .await
        {
            Ok(_) => Ok(candidate),
            Err(kube::Error::Api(error)) if error.code == 409 => {
                let existing = self
                    .secrets
                    .get(&name)
                    .await
                    .context("reading worker credential")?;
                pods::secret_token(&existing)
                    .with_context(|| format!("credential Secret {name} has no token"))
            }
            Err(error) => Err(error).context("creating worker credential"),
        }
    }

    /// Start one worker whose credential Portal accepted.
    pub async fn launch(&self, template: &WorkerTemplate, spec: &SharedWorkerSpec) -> Result<()> {
        self.ensure_workspace(template, spec.user_id).await?;
        let name = pods::pod_name(spec.session_id, spec.generation);
        let worker = pods::worker_pod(template, spec).with_context(|| {
            format!("{:?} sessions can't run on a shared host", spec.agent_type)
        })?;
        let pod = match self.pods.create(&PostParams::default(), &worker).await {
            Ok(pod) => pod,
            Err(kube::Error::Api(error)) if error.code == 409 => {
                self.pods.get(&name).await.context("reading worker pod")?
            }
            Err(error) => return Err(error).context("creating worker pod"),
        };
        info!(session = %spec.session_id, generation = spec.generation, "started worker {name}");
        // The worker is running either way: a credential left unowned here
        // is adopted by `tidy_credentials` on a later pass.
        if let Some(uid) = pod.metadata.uid {
            if let Err(error) = self.own_credential(&name, &uid).await {
                warn!("{error:#}; adopting on a later pass");
            }
        }
        Ok(())
    }

    /// Tie a credential Secret's lifetime to its pod, so deleting the pod
    /// deletes the credential. Idempotent.
    async fn own_credential(&self, name: &str, pod_uid: &str) -> Result<()> {
        self.secrets
            .patch(
                name,
                &PatchParams::default(),
                &Patch::Merge(&owner_patch(name, pod_uid)),
            )
            .await
            .with_context(|| format!("owning worker credential {name}"))?;
        Ok(())
    }

    /// Delete a worker pod; its credential goes with it.
    pub async fn delete(&self, name: &str) -> Result<()> {
        match self.pods.delete(name, &DeleteParams::default()).await {
            Ok(_) => {
                info!("deleting worker {name}");
                Ok(())
            }
            Err(kube::Error::Api(error)) if error.code == 404 => Ok(()),
            Err(error) => Err(error).with_context(|| format!("deleting worker {name}")),
        }
    }

    /// Settle credential Secrets no pod owns yet: one whose pod exists is
    /// adopted by it; one a wanted worker will still claim with is kept,
    /// since deleting it would make the retry claim with a different token;
    /// the rest are deleted.
    pub async fn tidy_credentials(
        &self,
        pods: &[ObservedPod],
        wanted: &HashSet<String>,
    ) -> Result<()> {
        let existing: HashMap<&str, Option<&str>> = pods
            .iter()
            .map(|pod| (pod.name.as_str(), pod.uid.as_deref()))
            .collect();
        let secrets = self
            .secrets
            .list(&ListParams::default().labels(&worker_selector()))
            .await
            .context("listing worker credentials")?;
        for secret in secrets.items {
            let Some(name) = secret.metadata.name else {
                continue;
            };
            let owned = secret
                .metadata
                .owner_references
                .is_some_and(|refs| !refs.is_empty());
            if owned {
                continue;
            }
            if let Some(pod_uid) = existing.get(name.as_str()) {
                if let Some(pod_uid) = pod_uid {
                    if let Err(error) = self.own_credential(&name, pod_uid).await {
                        warn!("{error:#}");
                    }
                }
                continue;
            }
            if wanted.contains(&name) {
                continue;
            }
            if let Err(error) = self.secrets.delete(&name, &DeleteParams::default()).await {
                warn!("could not delete orphaned credential {name}: {error}");
            }
        }
        Ok(())
    }
}

/// The merge patch that makes pod `name` the owner of its credential Secret.
/// Only metadata is set: an immutable Secret's data can't change.
fn owner_patch(name: &str, pod_uid: &str) -> Secret {
    Secret {
        metadata: ObjectMeta {
            owner_references: Some(vec![OwnerReference {
                api_version: "v1".into(),
                kind: "Pod".into(),
                name: name.to_owned(),
                uid: pod_uid.to_owned(),
                controller: Some(true),
                block_owner_deletion: None,
            }]),
            ..Default::default()
        },
        ..Default::default()
    }
}

/// Read a pod into the reconcile model. Pods without readable labels are not
/// ours to manage.
pub fn observe_pod(pod: &Pod) -> Option<ObservedPod> {
    let labels = pod.metadata.labels.as_ref()?;
    let session_id = labels.get(LABEL_SESSION)?.parse().ok()?;
    let generation = labels.get(LABEL_GENERATION)?.parse().ok()?;
    let status = pod.status.as_ref();
    let container = status
        .and_then(|status| status.container_statuses.as_ref())
        .and_then(|statuses| statuses.iter().find(|c| c.name == "worker"));
    let state = container.and_then(|c| c.state.as_ref());
    let pod_state = match status.and_then(|status| status.phase.as_deref()) {
        Some("Running") => PodState::Running,
        Some("Succeeded") | Some("Failed") => {
            let terminated = state.and_then(|s| s.terminated.as_ref());
            PodState::Exited {
                exit_code: terminated.map(|t| t.exit_code),
                reason: terminated
                    .and_then(|t| t.message.clone().filter(|m| !m.trim().is_empty()))
                    .map(|m| m.trim().to_owned())
                    .or_else(|| terminated.and_then(|t| t.reason.clone()))
                    .or_else(|| status.and_then(|s| s.reason.clone())),
            }
        }
        _ => match state
            .and_then(|s| s.waiting.as_ref())
            .and_then(|w| w.reason.clone())
        {
            Some(reason) if STUCK_START_REASONS.contains(&reason.as_str()) => PodState::Exited {
                exit_code: None,
                reason: Some(reason),
            },
            waiting => PodState::Pending {
                reason: waiting.or_else(|| {
                    status
                        .and_then(|s| s.conditions.as_ref())
                        .and_then(|conditions| {
                            conditions
                                .iter()
                                .find(|c| c.type_ == "PodScheduled" && c.status == "False")
                        })
                        .and_then(|c| c.reason.clone())
                }),
            },
        },
    };
    Some(ObservedPod {
        name: pod.metadata.name.clone()?,
        uid: pod.metadata.uid.clone(),
        session_id,
        generation,
        state: pod_state,
        deleting: pod.metadata.deletion_timestamp.is_some(),
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn pod(status: serde_json::Value) -> Pod {
        serde_json::from_value(json!({
            "metadata": {
                "name": "pw-x-g3",
                "labels": {
                    LABEL_SESSION: "00000000-0000-0000-0000-000000000001",
                    LABEL_GENERATION: "3",
                },
            },
            "status": status,
        }))
        .unwrap()
    }

    #[test]
    fn running_and_pending_pods() {
        let running = observe_pod(&pod(json!({"phase": "Running"}))).unwrap();
        assert_eq!(running.state, PodState::Running);
        assert_eq!(running.generation, 3);

        let creating = observe_pod(&pod(json!({
            "phase": "Pending",
            "containerStatuses": [{"name": "worker", "image": "i", "imageID": "", "ready": false,
                "restartCount": 0, "state": {"waiting": {"reason": "ContainerCreating"}}}],
        })))
        .unwrap();
        assert_eq!(
            creating.state,
            PodState::Pending {
                reason: Some("ContainerCreating".into())
            }
        );

        let pull_failed = observe_pod(&pod(json!({
            "phase": "Pending",
            "containerStatuses": [{"name": "worker", "image": "i", "imageID": "", "ready": false,
                "restartCount": 0, "state": {"waiting": {"reason": "ImagePullBackOff"}}}],
        })))
        .unwrap();
        assert_eq!(
            pull_failed.state,
            PodState::Exited {
                exit_code: None,
                reason: Some("ImagePullBackOff".into())
            }
        );

        let unschedulable = observe_pod(&pod(json!({
            "phase": "Pending",
            "conditions": [{"type": "PodScheduled", "status": "False", "reason": "Unschedulable"}],
        })))
        .unwrap();
        assert_eq!(
            unschedulable.state,
            PodState::Pending {
                reason: Some("Unschedulable".into())
            }
        );
    }

    /// The worker's termination message (its exit reason) wins over the
    /// kubelet's generic reason; an OOM kill keeps the kubelet's.
    #[test]
    fn exited_pods_carry_the_worker_reason() {
        let crashed = observe_pod(&pod(json!({
            "phase": "Failed",
            "containerStatuses": [{"name": "worker", "image": "i", "imageID": "", "ready": false,
                "restartCount": 0, "state": {"terminated": {"exitCode": 10, "reason": "Error",
                "message": "crashed_early\n"}}}],
        })))
        .unwrap();
        assert_eq!(
            crashed.state,
            PodState::Exited {
                exit_code: Some(10),
                reason: Some("crashed_early".into())
            }
        );
        let oom = observe_pod(&pod(json!({
            "phase": "Failed",
            "containerStatuses": [{"name": "worker", "image": "i", "imageID": "", "ready": false,
                "restartCount": 0, "state": {"terminated": {"exitCode": 137, "reason": "OOMKilled"}}}],
        })))
        .unwrap();
        assert_eq!(
            oom.state,
            PodState::Exited {
                exit_code: Some(137),
                reason: Some("OOMKilled".into())
            }
        );
        let evicted = observe_pod(&pod(json!({"phase": "Failed", "reason": "Evicted"}))).unwrap();
        assert_eq!(
            evicted.state,
            PodState::Exited {
                exit_code: None,
                reason: Some("Evicted".into())
            }
        );
    }

    #[test]
    fn unlabelled_pods_are_ignored() {
        let foreign: Pod = serde_json::from_value(json!({"metadata": {"name": "other"}})).unwrap();
        assert!(observe_pod(&foreign).is_none());
    }

    /// The ownership patch touches only metadata.ownerReferences: no data,
    /// type or immutable field that would conflict with the immutable Secret.
    #[test]
    fn owner_patch_sets_only_the_owner_reference() {
        let patch = serde_json::to_value(owner_patch("pw-x-g3", "uid-1")).unwrap();
        assert_eq!(
            patch,
            json!({
                "apiVersion": "v1",
                "kind": "Secret",
                "metadata": {"ownerReferences": [{
                    "apiVersion": "v1",
                    "kind": "Pod",
                    "name": "pw-x-g3",
                    "uid": "uid-1",
                    "controller": true,
                }]},
            })
        );
    }
}
