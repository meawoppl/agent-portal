# Shared computers on Kubernetes

A Kubernetes cluster can serve as one Portal **shared computer**. A single
controller per cluster asks Portal which sessions should run there and
starts one worker pod for each. Every user gets a private persistent
workspace. Only Claude and Codex sessions run on shared computers.

```
Portal ──reconcile/claim/status (machine credential)── agent-portal-controller
   ▲                                                         │ creates / deletes
   └──── session proxy (one worker credential per pod) ── worker pod per session
                                                             │ mounts
                                                    portal-ws-<user-id> PVC
```

## What is installed

All manifests are in [`deploy/kubernetes/`](../deploy/kubernetes):

| File | Contents |
|---|---|
| `namespaces.yaml` | `agent-portal-system` (controller) and `agent-portal-workers` (workers), both enforcing the `restricted` Pod Security Standard |
| `controller.yaml` | Controller ServiceAccount, its Role in the worker namespace, and a single-replica `Recreate` Deployment |
| `workers.yaml` | `agent-portal-worker` ServiceAccount (no bindings, token never mounted) and the worker NetworkPolicy |
| `kustomization.yaml` | Image tag and controller settings; the only file you edit |

Images are built by `.github/workflows/shared-launcher-images.yml` from
[`controller.Dockerfile`](../deploy/kubernetes/controller.Dockerfile) and
[`worker.Dockerfile`](../deploy/kubernetes/worker.Dockerfile). Every main
build publishes:

- `ghcr.io/meawoppl/agent-portal-controller:<portal-version>` and `:<full-commit>`
- `ghcr.io/meawoppl/agent-portal-worker:<portal-version>` and `:<full-commit>`

`<portal-version>` is `<major>.<minor>.<commit count>`, the same version the
Portal backend reports. Always run a controller and workers from the same
release, ideally the one your Portal server runs.

### Privileges

- The controller can only get/list/create/delete pods, get/list/create/patch/delete
  Secrets, and get/create PersistentVolumeClaims, all in `agent-portal-workers`. It
  has no cluster-scoped access. Kubernetes can't scope Secret access by name
  prefix, so its Secret permissions also cover the operator-provisioned
  `portal-provider-*` Secrets in that namespace; it never reads them, only
  mounts each into its owner's pods.
- Worker credential Secrets are immutable and owned by their pod, so they are
  deleted with it.
- Workers run as uid 1001 with no capabilities, a read-only root filesystem,
  no privilege escalation, no ServiceAccount token, and no service-link
  environment. They cannot reach the Kubernetes API, the node network, cloud
  metadata or other private addresses, and accept no inbound connections.
- Neither the controller's machine credential nor any cluster credential is
  ever given to a worker. A worker holds only its own session credential,
  which is valid for that session's current run and fenced by Portal when the
  run stops, is replaced, or its owner loses access.

## Install

You need `kubectl` access to create namespaces and RBAC, a default
StorageClass (or one you name), and owner rights on the shared computer in
Portal.

1. **Create the shared computer in Portal** and generate an enrollment code
   from its settings. The code is single-use and expires.

2. **Enroll.** Exchange the code for the host's machine credential:

   ```bash
   docker run --rm ghcr.io/meawoppl/agent-portal-controller:<version> \
     enroll --backend-url https://portal.example.com --code <enrollment-code>
   ```

   This prints `host_id=<uuid>` and `machine_token=ap_machine_…`. The token is
   shown once. An invalid, expired or already used code is rejected.

3. **Store the credential** (never commit it):

   ```bash
   kubectl apply -f deploy/kubernetes/namespaces.yaml
   kubectl -n agent-portal-system create secret generic portal-controller-machine \
     --from-literal=machine-token='ap_machine_…'
   ```

4. **Configure** `deploy/kubernetes/kustomization.yaml`: set the controller
   `newTag`, `PORTAL_BACKEND_URL`, `PORTAL_HOST_ID` and `WORKER_IMAGE` (same
   tag). Adjust worker resources and workspace size if needed.

5. **Apply:**

   ```bash
   kubectl apply -k deploy/kubernetes
   kubectl -n agent-portal-system logs deploy/agent-portal-controller -f
   ```

   The controller exits at startup if it cannot read its credential or list
   pods in the worker namespace. Once it reconciles, the shared computer shows
   as online in Portal.

The worker NetworkPolicy in `workers.yaml` applies to every pod in
`agent-portal-workers`: no inbound traffic, DNS only to the cluster DNS pods,
and otherwise only public IPv4 addresses. Adjust it before applying if:

- **Your cluster DNS is labelled differently.** The DNS rule matches pods
  labelled `k8s-app: kube-dns` in `kube-system` (kubeadm, k3s, GKE, EKS and
  AKS defaults). Check with
  `kubectl -n kube-system get pods -l k8s-app=kube-dns`, and change the
  namespace or label to match if that finds nothing; workers can't resolve
  any name otherwise.
- **Portal runs inside the same cluster.** Add an egress rule that allows the
  Portal Service; private addresses are otherwise blocked.
- **Your CNI doesn't enforce NetworkPolicy** (e.g. plain flannel), the policy
  is silently ignored. Use a CNI that enforces it (k3s's default does).

## Provider credentials

There are no cluster-wide provider credentials. Each session uses only its
owner's own Claude or Codex login, provided in one of two ways:

- **Login from a session.** The user logs in to Claude or Codex from a
  session on the shared computer. The login is stored in their workspace and
  persists across their later sessions there.
- **Operator-provisioned Secret.** Create a Secret named
  `portal-provider-<portal-user-id>` in `agent-portal-workers`. Only that
  user's worker pods mount it. Recognized keys:

  | Key | Installed as |
  |---|---|
  | `claude-credentials.json` | `~/.claude/.credentials.json` |
  | `codex-auth.json` | `~/.codex/auth.json` |

  ```bash
  kubectl -n agent-portal-workers create secret generic \
    portal-provider-<portal-user-id> \
    --from-file=claude-credentials.json=./credentials.json \
    --from-file=codex-auth.json=./auth.json
  ```

  At session start a file is copied into the workspace home only if that
  file does not already exist there, so a login refreshed during a session
  is never overwritten. To force a new credential, remove the file from the
  workspace (or the workspace itself) as well as updating the Secret.

The Portal user id is the opaque UUID shown in the shared computer's
roster; it is the only mapping from Portal user to Secret and workspace.

## Known limitation: Codex shell commands

Codex runs each shell command inside its own sandbox, built on bubblewrap
(bundled with Codex). That sandbox needs to create user namespaces, which the
worker pod's restricted security context (runtime-default seccomp and
AppArmor, no capabilities, no privilege escalation) does not allow. On a
Kubernetes shared computer, every Codex command that would run sandboxed
therefore fails with:

```
bwrap: No permissions to create new namespace, likely because the kernel does not allow non-privileged user namespaces.
```

The failure is shown in the session. Codex can still read and discuss code,
but it can't run commands or edit files through its sandbox. Claude sessions
are not affected. Installing a distribution bubblewrap package doesn't help;
it only silences Codex's "could not find bubblewrap on PATH" warning.

Do not work around this by relaxing the worker pod's security context
(unconfined seccomp or AppArmor, added capabilities, privileged pods): those
settings protect the node and other users' sessions. Whether Codex may run
commands with the pod itself as the only sandbox is pending a product
decision.

## Workspaces

Each user gets one PersistentVolumeClaim, `portal-ws-<portal-user-id>`, which
is mounted as `/workspace` (`$HOME`) in each of their sessions. It is created
on first use and **never deleted by the controller**, including when the user
loses access or the computer is transferred. Retention is the cluster
operator's call. To remove a user's data, make sure they have no running
session, then:

```bash
kubectl -n agent-portal-workers delete pvc portal-ws-<portal-user-id>
kubectl -n agent-portal-workers delete secret portal-provider-<portal-user-id> --ignore-not-found
```

Whether the underlying volume is erased depends on the StorageClass
`reclaimPolicy`.

With the default `ReadWriteOnce` access mode, a user's concurrent sessions
are scheduled onto the node that holds their volume. With an RWX
StorageClass set `WORKSPACE_ACCESS_MODE=ReadWriteMany` to spread them out.

## Operating

**Capacity and drain** are set in Portal, not in the cluster. Portal tells the
controller how many sessions may run and whether the computer is draining.
Portal enforces both at launch: while the computer is draining or full, a new
launch is refused (shown as draining or at capacity) and is never assigned to
the cluster. Running sessions are unaffected by either setting. Only sessions
already assigned when a limit is lowered or drain is turned on can be held by
the controller; they report "pending (capacity)" or "pending (draining)"
until room frees or drain is turned off.

**Lifecycle.** Each session runs in one pod named `pw-<session>-g<generation>`.
The controller never runs two pods for one session, never restarts an exited
pod, and deletes pods Portal no longer wants. When Portal stops a session, the
pod gets 30 seconds to shut down gracefully, and keeps its capacity slot until
it has gone. Failures are reported to Portal with a fixed reason (out of
memory, image pull, configuration, start failure), never with raw error text.
A start that fails on a cluster or Portal error is retried with backoff
(10 seconds, doubling) and shows as pending "start_retrying"; after five
failures the session fails with "Worker could not be started". If a worker's
stored credential is lost before its pod starts, the controller never claims
with a different one: the session fails with "Worker credential was lost" and
starting it again issues a fresh credential.

Each worker may use `WORKER_EPHEMERAL_STORAGE_LIMIT` (default 2Gi) of node
disk for logs and `/tmp`; exceeding it evicts that worker only.

**Restarting the controller** from Portal reinitializes the controller (it
re-reads its credential and the cluster) without touching running workers.
Deleting the controller pod has the same effect.

**Upgrading.** Change both image tags in `kustomization.yaml` and re-apply.
The controller is replaced in place (`Recreate`), and running sessions are not
interrupted. They keep their current image until their next start.

**Rotating the machine credential.** For routine rotation, retire the enrollment once the computer is idle:

1. Turn on drain in Portal, then stop the remaining sessions or wait for them
   to finish, until Portal shows no running sessions.
2. Retire the enrollment, generate a new code and enroll again (step 2 of
   Install).
3. Replace the Secret and restart the controller, which reads its credential
   only at startup or on a Portal restart:

   ```bash
   kubectl -n agent-portal-system create secret generic portal-controller-machine \
     --from-literal=machine-token='ap_machine_…' --dry-run=client -o yaml | kubectl apply -f -
   kubectl -n agent-portal-system rollout restart deploy/agent-portal-controller
   ```

4. Turn drain off. Workspaces are unaffected throughout.

**Emergency revocation.** The owner can revoke a machine credential while
the controller is offline. Portal drains the computer, invalidates outstanding
enrollment codes and worker credentials, and requests worker teardown. Enroll
a replacement controller to reconcile the stopped workloads. The computer
stays drained until the controller reports zero running workers, Portal has
received all pending stop acknowledgments, and an operator turns drain off.

**Transferring ownership.** The current owner sends a transfer offer in Portal.
The invited user or a current administrator of the recipient organization must
accept while the computer is drained and teardown is complete. Acceptance
resets the audience to Private, removes old grants and invalidates enrollment.
The recipient can then enroll again and ask the cluster operator to replace
the controller credential as in rotation above. A transfer changes nothing
in the cluster, and Portal cannot revoke cluster access: the cluster's
administrators (anyone with `kubectl` or cluster-admin rights) keep full
infrastructure access, including to every `portal-provider-*` Secret, and
every `portal-ws-<user-id>` PVC and its data stays on that cluster. The new owner
should agree with the cluster operator on which workspaces to keep. Workspace
retention and removal are always handled with `kubectl` (see Workspaces), never
by Portal or the controller.

**Uninstalling.** `kubectl delete -k deploy/kubernetes` deletes the
namespaces, **including every workspace**. To keep the workspaces, delete only
the controller Deployment and worker pods, or back up the PVCs first.

## Troubleshooting

| Symptom | Check |
|---|---|
| Computer offline in Portal | Controller logs; `PORTAL_BACKEND_URL` reachable; Secret `portal-controller-machine` present |
| Launch refused "at capacity" / "draining" | Capacity and drain settings in Portal |
| Session pending "capacity" / "draining" | A limit was lowered or drain turned on after it was assigned |
| Session pending "Unschedulable" | Node resources vs. `WORKER_*_REQUEST`; for RWO workspaces, the node holding the user's volume |
| Failed "Could not pull worker image" | `WORKER_IMAGE` tag exists and the cluster can pull from ghcr.io (with `WORKER_IMAGE_PULL_POLICY=Never`, that it is preloaded on every node) |
| Pending "start_retrying" / failed "Worker could not be started" | Controller logs for the failing cluster or Portal call |
| Agent cannot resolve or reach anything | The NetworkPolicy DNS rule matches your cluster DNS (see Install) |
| Codex commands fail with "bwrap: No permissions to create new namespace" | Expected; see Known limitation: Codex shell commands |
| Session starts but the agent cannot authenticate | The user's login in their workspace, or `portal-provider-<user-id>` |

Pod state: `kubectl -n agent-portal-workers get pods -L agent-portal.dev/session-id,agent-portal.dev/user-id`.
