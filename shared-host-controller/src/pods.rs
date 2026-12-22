//! The Kubernetes objects for one worker: its pod, its credential Secret,
//! and the owner's workspace volume.
//!
//! Every worker is locked down the same way: no ServiceAccount token, no
//! service-link environment, non-root, read-only root filesystem, no
//! capabilities, no privilege escalation. It sees exactly one session
//! credential, the owner's workspace, and (if the operator provisioned one)
//! the owner's provider credentials. Nothing in it can act on the cluster.

use std::collections::BTreeMap;

use k8s_openapi::api::core::v1::{
    Affinity, Capabilities, Container, EmptyDirVolumeSource, EnvVar, PersistentVolumeClaim,
    PersistentVolumeClaimSpec, PersistentVolumeClaimVolumeSource, Pod, PodAffinity,
    PodAffinityTerm, PodSecurityContext, PodSpec, ResourceRequirements, SeccompProfile, Secret,
    SecretVolumeSource, SecurityContext, Volume, VolumeMount, VolumeResourceRequirements,
};
use k8s_openapi::apimachinery::pkg::api::resource::Quantity;
use k8s_openapi::apimachinery::pkg::apis::meta::v1::{LabelSelector, ObjectMeta};
use k8s_openapi::ByteString;
use uuid::Uuid;

use crate::api::SharedWorkerSpec;

pub const MANAGED_BY: &str = "agent-portal-controller";
pub const LABEL_MANAGED_BY: &str = "app.kubernetes.io/managed-by";
pub const LABEL_SESSION: &str = "agent-portal.dev/session-id";
pub const LABEL_GENERATION: &str = "agent-portal.dev/generation";
pub const LABEL_USER: &str = "agent-portal.dev/user-id";
pub const LABEL_COMPONENT: &str = "app.kubernetes.io/component";

/// The ServiceAccount workers run as. It has no RoleBindings, and its token
/// is never mounted.
pub const WORKER_SERVICE_ACCOUNT: &str = "agent-portal-worker";

/// Settings for the worker objects, from the controller's configuration.
#[derive(Debug, Clone)]
pub struct WorkerTemplate {
    pub image: String,
    pub image_pull_policy: String,
    /// Portal's WebSocket base (`ws(s)://host[/prefix]`) the worker's proxy
    /// dials; see [`worker_backend_url`].
    pub backend_url: String,
    pub cpu_request: String,
    pub cpu_limit: String,
    pub memory_request: String,
    pub memory_limit: String,
    /// Caps node-local disk (logs and `/tmp`), so one worker can't put its
    /// node under disk pressure.
    pub ephemeral_storage_limit: String,
    pub workspace_size: String,
    pub workspace_storage_class: Option<String>,
    /// `ReadWriteOnce` co-locates a user's workers on one node so they can
    /// share the volume; `ReadWriteMany` lets them spread out.
    pub workspace_access_mode: String,
}

/// The worker's backend URL for the controller's Portal URL. The controller
/// speaks HTTP(S) to Portal; the worker's proxy needs the matching
/// `ws(s)://` base, to which it appends its own `/ws/...` endpoint path.
pub fn worker_backend_url(portal_url: &str) -> anyhow::Result<String> {
    let url = reqwest::Url::parse(portal_url)
        .map_err(|error| anyhow::anyhow!("invalid Portal URL {portal_url:?}: {error}"))?;
    if !matches!(url.scheme(), "http" | "https") {
        anyhow::bail!("Portal URL {portal_url:?} must be http:// or https://");
    }
    if url.query().is_some() || url.fragment().is_some() {
        anyhow::bail!("Portal URL {portal_url:?} must not have a query or fragment");
    }
    Ok(shared::urls::http_to_ws(url.as_str().trim_end_matches('/')))
}

pub fn pod_name(session_id: Uuid, generation: i64) -> String {
    format!("pw-{session_id}-g{generation}")
}

/// The owner's workspace volume: one per user per host. The name is derived
/// from the opaque Portal user id only.
pub fn workspace_name(user_id: Uuid) -> String {
    format!("portal-ws-{user_id}")
}

/// The Secret an operator may create with the owner's provider logins
/// (`claude-credentials.json`, `codex-auth.json`). Optional.
pub fn provider_secret_name(user_id: Uuid) -> String {
    format!("portal-provider-{user_id}")
}

/// The `--agent` value for an agent a shared host may run. Shared hosts run
/// Claude and Codex only.
pub fn agent_arg(agent: shared::AgentType) -> Option<&'static str> {
    match agent {
        shared::AgentType::Claude => Some("claude"),
        shared::AgentType::Codex => Some("codex"),
        shared::AgentType::Muse | shared::AgentType::Antigravity => None,
    }
}

fn labels(spec: &SharedWorkerSpec) -> BTreeMap<String, String> {
    BTreeMap::from([
        (LABEL_MANAGED_BY.to_owned(), MANAGED_BY.to_owned()),
        (LABEL_COMPONENT.to_owned(), "worker".to_owned()),
        (LABEL_SESSION.to_owned(), spec.session_id.to_string()),
        (LABEL_GENERATION.to_owned(), spec.generation.to_string()),
        (LABEL_USER.to_owned(), spec.user_id.to_string()),
    ])
}

/// A fresh candidate worker credential: `ap_worker_` and 32 lowercase hex
/// digits. Portal binds it to the session generation on claim.
pub fn new_worker_token() -> String {
    format!("ap_worker_{}", Uuid::new_v4().simple())
}

/// The token a credential Secret holds.
pub fn secret_token(secret: &Secret) -> Option<String> {
    let bytes = &secret.data.as_ref()?.get("token")?.0;
    String::from_utf8(bytes.clone())
        .ok()
        .filter(|token| !token.is_empty())
}

/// The credential Secret for one worker generation. Created before the
/// claim, then owned by the pod, so it is deleted with the pod.
pub fn token_secret(spec: &SharedWorkerSpec, token: &str) -> Secret {
    Secret {
        metadata: ObjectMeta {
            name: Some(pod_name(spec.session_id, spec.generation)),
            labels: Some(labels(spec)),
            ..Default::default()
        },
        type_: Some("Opaque".to_owned()),
        // The token never changes for a generation; only the metadata
        // (the owner reference) is patched later.
        immutable: Some(true),
        data: Some(BTreeMap::from([(
            "token".to_owned(),
            ByteString(token.as_bytes().to_vec()),
        )])),
        ..Default::default()
    }
}

pub fn workspace_claim(template: &WorkerTemplate, user_id: Uuid) -> PersistentVolumeClaim {
    PersistentVolumeClaim {
        metadata: ObjectMeta {
            name: Some(workspace_name(user_id)),
            labels: Some(BTreeMap::from([
                (LABEL_MANAGED_BY.to_owned(), MANAGED_BY.to_owned()),
                (LABEL_COMPONENT.to_owned(), "workspace".to_owned()),
                (LABEL_USER.to_owned(), user_id.to_string()),
            ])),
            ..Default::default()
        },
        spec: Some(PersistentVolumeClaimSpec {
            access_modes: Some(vec![template.workspace_access_mode.clone()]),
            resources: Some(VolumeResourceRequirements {
                requests: Some(quantities([("storage", &template.workspace_size)])),
                ..Default::default()
            }),
            storage_class_name: template.workspace_storage_class.clone(),
            ..Default::default()
        }),
        ..Default::default()
    }
}

fn quantities<const N: usize>(entries: [(&str, &String); N]) -> BTreeMap<String, Quantity> {
    entries
        .into_iter()
        .map(|(key, value)| (key.to_owned(), Quantity(value.clone())))
        .collect()
}

fn mount(name: &str, path: &str, read_only: bool) -> VolumeMount {
    VolumeMount {
        name: name.to_owned(),
        mount_path: path.to_owned(),
        read_only: read_only.then_some(true),
        ..Default::default()
    }
}

fn env(name: &str, value: &str) -> EnvVar {
    EnvVar {
        name: name.to_owned(),
        value: Some(value.to_owned()),
        ..Default::default()
    }
}

/// A Secret mounted group-readable: the files are root-owned and the pod's
/// fsGroup grants the worker read access.
fn secret_volume(name: &str, secret_name: String, optional: bool) -> Volume {
    Volume {
        name: name.to_owned(),
        secret: Some(SecretVolumeSource {
            secret_name: Some(secret_name),
            optional: optional.then_some(true),
            default_mode: Some(0o440),
            ..Default::default()
        }),
        ..Default::default()
    }
}

/// The worker pod, or `None` for an agent shared hosts don't run.
pub fn worker_pod(template: &WorkerTemplate, spec: &SharedWorkerSpec) -> Option<Pod> {
    let name = pod_name(spec.session_id, spec.generation);
    let session_id = spec.session_id.to_string();
    let mut args = vec![
        "worker".to_owned(),
        "--session-id".to_owned(),
        session_id,
        "--agent".to_owned(),
        agent_arg(spec.agent_type)?.to_owned(),
        // One token, so a name starting with '-' is never read as a flag.
        format!("--session-name={}", spec.session_name),
    ];
    if spec.resume {
        args.push("--resume".to_owned());
    }
    let container = Container {
        name: "worker".to_owned(),
        image: Some(template.image.clone()),
        image_pull_policy: Some(template.image_pull_policy.clone()),
        args: Some(args),
        env: Some(vec![
            env("HOME", "/workspace"),
            env("PORTAL_BACKEND_URL", &template.backend_url),
        ]),
        resources: Some(ResourceRequirements {
            requests: Some(quantities([
                ("cpu", &template.cpu_request),
                ("memory", &template.memory_request),
            ])),
            limits: Some(quantities([
                ("cpu", &template.cpu_limit),
                ("memory", &template.memory_limit),
                ("ephemeral-storage", &template.ephemeral_storage_limit),
            ])),
            ..Default::default()
        }),
        security_context: Some(SecurityContext {
            allow_privilege_escalation: Some(false),
            read_only_root_filesystem: Some(true),
            capabilities: Some(Capabilities {
                drop: Some(vec!["ALL".to_owned()]),
                ..Default::default()
            }),
            ..Default::default()
        }),
        termination_message_path: Some("/dev/termination-log".to_owned()),
        termination_message_policy: Some("File".to_owned()),
        volume_mounts: Some(vec![
            mount("workspace", "/workspace", false),
            mount("credential", "/var/run/portal", true),
            mount("provider", "/var/run/portal-provider", true),
            mount("tmp", "/tmp", false),
        ]),
        ..Default::default()
    };
    let volumes = vec![
        Volume {
            name: "workspace".to_owned(),
            persistent_volume_claim: Some(PersistentVolumeClaimVolumeSource {
                claim_name: workspace_name(spec.user_id),
                ..Default::default()
            }),
            ..Default::default()
        },
        secret_volume("credential", name.clone(), false),
        secret_volume("provider", provider_secret_name(spec.user_id), true),
        Volume {
            name: "tmp".to_owned(),
            empty_dir: Some(EmptyDirVolumeSource {
                size_limit: Some(Quantity(template.ephemeral_storage_limit.clone())),
                ..Default::default()
            }),
            ..Default::default()
        },
    ];
    // A ReadWriteOnce volume attaches to one node: keep the user's workers
    // together. A pod matching its own term may be the first.
    let affinity = (template.workspace_access_mode == "ReadWriteOnce").then(|| Affinity {
        pod_affinity: Some(PodAffinity {
            required_during_scheduling_ignored_during_execution: Some(vec![PodAffinityTerm {
                label_selector: Some(LabelSelector {
                    match_labels: Some(BTreeMap::from([
                        (LABEL_USER.to_owned(), spec.user_id.to_string()),
                        (LABEL_COMPONENT.to_owned(), "worker".to_owned()),
                    ])),
                    ..Default::default()
                }),
                topology_key: "kubernetes.io/hostname".to_owned(),
                ..Default::default()
            }]),
            ..Default::default()
        }),
        ..Default::default()
    });
    Some(Pod {
        metadata: ObjectMeta {
            name: Some(name),
            labels: Some(labels(spec)),
            ..Default::default()
        },
        spec: Some(PodSpec {
            restart_policy: Some("Never".to_owned()),
            service_account_name: Some(WORKER_SERVICE_ACCOUNT.to_owned()),
            automount_service_account_token: Some(false),
            enable_service_links: Some(false),
            termination_grace_period_seconds: Some(30),
            security_context: Some(PodSecurityContext {
                run_as_non_root: Some(true),
                run_as_user: Some(1001),
                run_as_group: Some(1001),
                fs_group: Some(1001),
                fs_group_change_policy: Some("OnRootMismatch".to_owned()),
                seccomp_profile: Some(SeccompProfile {
                    type_: "RuntimeDefault".to_owned(),
                    ..Default::default()
                }),
                ..Default::default()
            }),
            containers: vec![container],
            volumes: Some(volumes),
            affinity,
            ..Default::default()
        }),
        ..Default::default()
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn template(access: &str) -> WorkerTemplate {
        WorkerTemplate {
            image: "ghcr.io/meawoppl/agent-portal-worker:test".into(),
            image_pull_policy: "IfNotPresent".into(),
            backend_url: "wss://portal.example".into(),
            cpu_request: "250m".into(),
            cpu_limit: "2".into(),
            memory_request: "512Mi".into(),
            memory_limit: "4Gi".into(),
            ephemeral_storage_limit: "2Gi".into(),
            workspace_size: "20Gi".into(),
            workspace_storage_class: None,
            workspace_access_mode: access.into(),
        }
    }

    #[test]
    fn worker_backend_url_is_the_websocket_base() {
        for (portal, worker) in [
            ("https://portal.example", "wss://portal.example"),
            ("https://portal.example/", "wss://portal.example"),
            ("HTTPS://Portal.Example:8443/", "wss://portal.example:8443"),
            ("http://portal.local:3000", "ws://portal.local:3000"),
            ("https://example.com/portal/", "wss://example.com/portal"),
        ] {
            assert_eq!(worker_backend_url(portal).unwrap(), worker, "{portal}");
        }
        for bad in [
            "portal.example",
            "wss://portal.example",
            "ftp://portal.example",
            "https://portal.example/?x=1",
        ] {
            assert!(worker_backend_url(bad).is_err(), "{bad}");
        }
    }

    fn spec(resume: bool) -> SharedWorkerSpec {
        SharedWorkerSpec {
            session_id: Uuid::from_u128(1),
            user_id: Uuid::from_u128(2),
            generation: 7,
            agent_type: shared::AgentType::Codex,
            desired_running: true,
            resume,
            session_name: "fix tests".into(),
        }
    }

    /// The worker can't touch the cluster or escalate: no SA token, no
    /// service links, non-root, read-only root, no capabilities.
    #[test]
    fn the_worker_pod_is_locked_down() {
        let pod =
            serde_json::to_value(worker_pod(&template("ReadWriteOnce"), &spec(false)).unwrap())
                .unwrap();
        let spec = &pod["spec"];
        assert_eq!(spec["automountServiceAccountToken"], false);
        assert_eq!(spec["enableServiceLinks"], false);
        assert_eq!(spec["serviceAccountName"], WORKER_SERVICE_ACCOUNT);
        assert_eq!(spec["restartPolicy"], "Never");
        assert_eq!(spec["securityContext"]["runAsNonRoot"], true);
        let container = &spec["containers"][0];
        assert_eq!(
            container["securityContext"]["allowPrivilegeEscalation"],
            false
        );
        assert_eq!(container["securityContext"]["readOnlyRootFilesystem"], true);
        assert_eq!(
            container["securityContext"]["capabilities"]["drop"],
            json!(["ALL"])
        );
        assert!(spec.get("hostNetwork").is_none() && spec.get("hostPID").is_none());
        // The credential is a file, never an environment variable.
        let env = container["env"].as_array().unwrap();
        assert!(env.iter().all(|var| var.get("valueFrom").is_none()));
        assert!(!env
            .iter()
            .any(|var| var["name"].as_str().unwrap().contains("TOKEN")));
    }

    /// Only the owner's workspace and provider Secret are mounted, and the
    /// session arguments reach the worker command.
    #[test]
    fn the_worker_pod_mounts_only_its_owners_volumes() {
        let pod =
            serde_json::to_value(worker_pod(&template("ReadWriteOnce"), &spec(true)).unwrap())
                .unwrap();
        let volumes = &pod["spec"]["volumes"];
        assert_eq!(
            volumes[0]["persistentVolumeClaim"]["claimName"],
            "portal-ws-00000000-0000-0000-0000-000000000002"
        );
        assert_eq!(
            volumes[1]["secret"]["secretName"],
            "pw-00000000-0000-0000-0000-000000000001-g7"
        );
        assert_eq!(volumes[2]["secret"]["optional"], true);
        assert_eq!(
            volumes[2]["secret"]["secretName"],
            "portal-provider-00000000-0000-0000-0000-000000000002"
        );
        assert_eq!(
            pod["spec"]["containers"][0]["args"],
            json!([
                "worker",
                "--session-id",
                "00000000-0000-0000-0000-000000000001",
                "--agent",
                "codex",
                "--session-name=fix tests",
                "--resume"
            ])
        );
        assert_eq!(pod["metadata"]["labels"][LABEL_GENERATION], "7");
    }

    /// ReadWriteOnce keeps a user's workers on one node; ReadWriteMany
    /// doesn't constrain scheduling.
    #[test]
    fn affinity_follows_the_workspace_access_mode() {
        let rwo =
            serde_json::to_value(worker_pod(&template("ReadWriteOnce"), &spec(false)).unwrap())
                .unwrap();
        let term = &rwo["spec"]["affinity"]["podAffinity"]
            ["requiredDuringSchedulingIgnoredDuringExecution"][0];
        assert_eq!(term["topologyKey"], "kubernetes.io/hostname");
        assert_eq!(
            term["labelSelector"]["matchLabels"][LABEL_USER],
            "00000000-0000-0000-0000-000000000002"
        );
        let rwx =
            serde_json::to_value(worker_pod(&template("ReadWriteMany"), &spec(false)).unwrap())
                .unwrap();
        assert!(rwx["spec"].get("affinity").is_none());
    }

    #[test]
    fn workspace_claim_shape() {
        let mut t = template("ReadWriteOnce");
        t.workspace_storage_class = Some("fast".into());
        let claim = serde_json::to_value(workspace_claim(&t, Uuid::from_u128(2))).unwrap();
        assert_eq!(
            claim["metadata"]["name"],
            "portal-ws-00000000-0000-0000-0000-000000000002"
        );
        assert_eq!(claim["spec"]["accessModes"], json!(["ReadWriteOnce"]));
        assert_eq!(claim["spec"]["resources"]["requests"]["storage"], "20Gi");
        assert_eq!(claim["spec"]["storageClassName"], "fast");
    }

    #[test]
    fn token_secret_holds_only_the_token() {
        let secret = token_secret(&spec(false), "tok");
        assert_eq!(secret_token(&secret).as_deref(), Some("tok"));
        let data = secret.data.unwrap();
        assert_eq!(data.len(), 1);
        assert_eq!(data["token"].0, b"tok");
        assert_eq!(secret.immutable, Some(true));
        assert_eq!(
            secret.metadata.name.unwrap(),
            "pw-00000000-0000-0000-0000-000000000001-g7"
        );
    }

    /// Candidates have the agreed shape and never repeat.
    #[test]
    fn worker_tokens_are_prefixed_hex_and_unique() {
        let token = new_worker_token();
        let hex = token.strip_prefix("ap_worker_").unwrap();
        assert_eq!(hex.len(), 32);
        assert!(hex
            .chars()
            .all(|c| c.is_ascii_hexdigit() && !c.is_ascii_uppercase()));
        assert_ne!(token, new_worker_token());
    }
}
