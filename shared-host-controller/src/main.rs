//! `agent-portal-controller`: runs an Agent Portal shared host's sessions as
//! Kubernetes worker pods.
//!
//! One controller per cluster (one replica, `Recreate` rollout). Each pass it
//! reads its worker pods, asks Portal for the host's desired workers, and
//! converges: claims a session credential and starts a pod for each new
//! worker, deletes pods Portal no longer wants, and reports each worker's
//! lifecycle. Worker pods don't depend on the controller while they run, so
//! a controller restart or upgrade never interrupts a session.

/// The release this binary was built as: `major.minor.<commit count>`, the
/// version its images are tagged with. Reported by `--version`, in the
/// User-Agent, and to Portal at enrollment and on every reconcile.
pub(crate) const BUILD_INFO: shared::build_info::BuildInfo = shared::build_info!();

mod api;
mod cluster;
mod pods;
mod reconcile;

use std::collections::{HashMap, HashSet};
use std::path::PathBuf;
use std::time::{Duration, Instant};

use anyhow::{Context, Result};
use clap::{Parser, Subcommand};
use tokio::signal::unix::{signal, SignalKind};
use tracing::{error, info, warn};
use uuid::Uuid;

use crate::api::{PortalClient, Refusal, SharedWorkerPhase, SharedWorkerStatus};
use crate::cluster::Cluster;
use crate::pods::WorkerTemplate;

/// After a worker fails to start, wait this long before trying it again,
/// doubling per failure up to [`START_RETRY_MAX`].
const START_RETRY: Duration = Duration::from_secs(10);
const START_RETRY_MAX: Duration = Duration::from_secs(300);
/// Failed starts of one generation before it is reported failed.
const START_ATTEMPTS: u32 = 5;
/// Consecutive fresh snapshots that still want a generation whose claim
/// Portal refused as stale. Past this, Portal holds a different credential
/// for it (its candidate Secret was lost) and the generation can't start.
const STALE_CLAIMS: u32 = 3;

#[derive(Parser)]
#[command(name = "agent-portal-controller", version = BUILD_INFO.version, about)]
struct Cli {
    #[command(subcommand)]
    command: Command,
}

#[derive(Subcommand)]
enum Command {
    /// Exchange a one-time enrollment code for this host's machine
    /// credential and print it, for the operator to store as a Secret.
    Enroll {
        #[arg(long, env = "PORTAL_BACKEND_URL")]
        backend_url: String,
        #[arg(long)]
        code: String,
    },
    /// Run the controller.
    Run(Box<RunArgs>),
}

#[derive(clap::Args)]
struct RunArgs {
    #[arg(long, env = "PORTAL_BACKEND_URL")]
    backend_url: String,
    #[arg(long, env = "PORTAL_HOST_ID")]
    host_id: Uuid,
    /// File holding the host's machine credential (a mounted Secret key).
    #[arg(
        long,
        env = "PORTAL_MACHINE_TOKEN_FILE",
        default_value = "/var/run/portal-controller/machine-token"
    )]
    machine_token_file: PathBuf,
    /// Namespace the worker pods, credentials and workspaces live in.
    #[arg(long, env = "WORKER_NAMESPACE", default_value = "agent-portal-workers")]
    worker_namespace: String,
    #[arg(long, env = "WORKER_IMAGE")]
    worker_image: String,
    #[arg(long, env = "WORKER_IMAGE_PULL_POLICY", default_value = "IfNotPresent")]
    worker_image_pull_policy: String,
    #[arg(long, env = "WORKER_CPU_REQUEST", default_value = "250m")]
    worker_cpu_request: String,
    #[arg(long, env = "WORKER_CPU_LIMIT", default_value = "2")]
    worker_cpu_limit: String,
    #[arg(long, env = "WORKER_MEMORY_REQUEST", default_value = "1Gi")]
    worker_memory_request: String,
    #[arg(long, env = "WORKER_MEMORY_LIMIT", default_value = "4Gi")]
    worker_memory_limit: String,
    /// Node-local disk a worker may use (container logs and `/tmp`).
    #[arg(long, env = "WORKER_EPHEMERAL_STORAGE_LIMIT", default_value = "2Gi")]
    worker_ephemeral_storage_limit: String,
    #[arg(long, env = "WORKSPACE_SIZE", default_value = "20Gi")]
    workspace_size: String,
    #[arg(long, env = "WORKSPACE_STORAGE_CLASS")]
    workspace_storage_class: Option<String>,
    #[arg(long, env = "WORKSPACE_ACCESS_MODE", default_value = "ReadWriteOnce",
        value_parser = ["ReadWriteOnce", "ReadWriteMany"])]
    workspace_access_mode: String,
    /// Seconds between reconcile passes.
    #[arg(long, env = "RECONCILE_INTERVAL_SECS", default_value_t = 10)]
    interval_secs: u64,
}

#[tokio::main]
async fn main() -> Result<()> {
    tracing_subscriber::fmt()
        .with_env_filter(
            tracing_subscriber::EnvFilter::try_from_default_env()
                .unwrap_or_else(|_| tracing_subscriber::EnvFilter::new("info")),
        )
        .json()
        .init();
    shared::build_info::register(BUILD_INFO)
        .map_err(|actual| anyhow::anyhow!("build identity already set to {actual:?}"))?;
    rustls::crypto::ring::default_provider()
        .install_default()
        .map_err(|_| anyhow::anyhow!("installing the rustls crypto provider"))?;

    match Cli::parse().command {
        Command::Enroll { backend_url, code } => {
            let enrolled = api::enroll(&api::http_client()?, &backend_url, &code).await?;
            println!("host_id={}", enrolled.host_id);
            println!("machine_token={}", enrolled.machine_token);
            Ok(())
        }
        Command::Run(args) => run(*args).await,
    }
}

/// Everything a pass talks to, rebuilt from configuration on a restart.
struct Controller {
    portal: PortalClient,
    cluster: Cluster,
}

/// Read the machine credential and connect to the cluster afresh.
async fn connect(args: &RunArgs) -> Result<Controller> {
    let machine_token = std::fs::read_to_string(&args.machine_token_file)
        .with_context(|| format!("reading {}", args.machine_token_file.display()))?
        .trim()
        .to_owned();
    anyhow::ensure!(
        !machine_token.is_empty(),
        "the machine credential file is empty"
    );
    let portal = PortalClient::new(
        api::http_client()?,
        &args.backend_url,
        args.host_id,
        machine_token,
    );
    let client = kube::Client::try_default()
        .await
        .context("connecting to the cluster")?;
    let cluster = Cluster::new(client, &args.worker_namespace);
    // Prove the connection works before it is used or acknowledged.
    cluster.observe().await?;
    Ok(Controller { portal, cluster })
}

async fn run(args: RunArgs) -> Result<()> {
    let template = WorkerTemplate {
        image: args.worker_image.clone(),
        image_pull_policy: args.worker_image_pull_policy.clone(),
        backend_url: pods::worker_backend_url(&args.backend_url)?,
        cpu_request: args.worker_cpu_request.clone(),
        cpu_limit: args.worker_cpu_limit.clone(),
        memory_request: args.worker_memory_request.clone(),
        memory_limit: args.worker_memory_limit.clone(),
        ephemeral_storage_limit: args.worker_ephemeral_storage_limit.clone(),
        workspace_size: args.workspace_size.clone(),
        workspace_storage_class: args.workspace_storage_class.clone(),
        workspace_access_mode: args.workspace_access_mode.clone(),
    };
    let mut controller = connect(&args).await?;
    info!(host = %args.host_id, namespace = %args.worker_namespace, "controller started");

    let mut state = State::default();
    let mut terminate = signal(SignalKind::terminate()).context("installing SIGTERM handler")?;
    let interval = Duration::from_secs(args.interval_secs.max(1));
    loop {
        match pass(&controller, &template, &mut state).await {
            Ok(Some(generation)) => match restart(&args, generation).await {
                Ok(fresh) => {
                    controller = fresh;
                    state.acknowledged_restart = Some(generation);
                    info!(generation, "controller reinitialized");
                }
                Err(error) => error!("reinitialization failed: {error:#}"),
            },
            Ok(None) => {}
            Err(error) => error!("reconcile pass failed: {error:#}"),
        }
        tokio::select! {
            _ = tokio::time::sleep(interval) => {}
            _ = terminate.recv() => {
                info!("SIGTERM: controller stopping; workers keep running");
                return Ok(());
            }
        }
    }
}

/// Reinitialize from configuration, then acknowledge the restart with the
/// fresh connection. Workers are not touched.
async fn restart(args: &RunArgs, generation: i64) -> Result<Controller> {
    let fresh = connect(args).await?;
    match fresh.portal.acknowledge_restart(generation).await? {
        Ok(()) | Err(Refusal::Stale) => Ok(fresh),
        Err(Refusal::Forbidden) => anyhow::bail!("restart acknowledgement forbidden"),
    }
}

/// What the controller remembers between passes. Losing it (a restart) only
/// means statuses are re-sent once.
#[derive(Default)]
struct State {
    reported: HashMap<Uuid, SharedWorkerStatus>,
    attempts: HashMap<(Uuid, i64), Attempts>,
    acknowledged_restart: Option<i64>,
}

/// How starting one worker generation went.
#[derive(Debug)]
enum StartOutcome {
    Launched,
    /// Portal refused the claim.
    Refused(Refusal),
    /// A cluster or Portal call failed, usually transiently.
    Failed,
}

/// Start bookkeeping for one worker generation that has not launched yet.
#[derive(Debug, Default)]
struct Attempts {
    failures: u32,
    stale_claims: u32,
    retry_at: Option<Instant>,
}

impl Attempts {
    fn due(&self, now: Instant) -> bool {
        self.retry_at.is_none_or(|at| now >= at)
    }

    /// Record an attempt that did not launch, returning the status to report.
    /// Reasons are fixed labels: error text can carry cluster or Portal
    /// details that don't belong in a user-visible status.
    fn record(&mut self, outcome: &StartOutcome, now: Instant) -> Option<SharedWorkerStatus> {
        let (phase, reason) = match outcome {
            StartOutcome::Launched => return None,
            // The grant is inactive or the stop has been requested; the next
            // snapshot no longer wants this worker.
            StartOutcome::Refused(Refusal::Forbidden) => return None,
            // Usually a generation Portal has just replaced, which the next
            // snapshot drops. If fresh snapshots keep wanting it, Portal holds
            // a credential the controller no longer has: give up visibly
            // rather than claim with a different bearer forever.
            StartOutcome::Refused(Refusal::Stale) => {
                self.stale_claims += 1;
                if self.stale_claims < STALE_CLAIMS {
                    return None;
                }
                self.retry_at = Some(now + START_RETRY_MAX);
                (SharedWorkerPhase::Failed, "credential_lost")
            }
            StartOutcome::Failed => {
                self.failures += 1;
                self.stale_claims = 0;
                if self.failures >= START_ATTEMPTS {
                    self.retry_at = Some(now + START_RETRY_MAX);
                    (SharedWorkerPhase::Failed, "start_failed")
                } else {
                    self.retry_at = Some(now + start_backoff(self.failures));
                    (SharedWorkerPhase::Pending, "start_retrying")
                }
            }
        };
        Some(SharedWorkerStatus {
            generation: 0,
            status: phase,
            reason: Some(reason.to_owned()),
            exit_code: None,
        })
    }
}

fn start_backoff(failures: u32) -> Duration {
    START_RETRY
        .saturating_mul(1 << failures.saturating_sub(1).min(8))
        .min(START_RETRY_MAX)
}

/// One reconcile pass. Returns a restart generation to acknowledge, if
/// Portal asked for one this controller hasn't done yet.
async fn pass(
    controller: &Controller,
    template: &WorkerTemplate,
    state: &mut State,
) -> Result<Option<i64>> {
    let Controller { portal, cluster } = controller;
    let pods = cluster.observe().await?;
    let running = pods
        .iter()
        .filter(|pod| !matches!(pod.state, reconcile::PodState::Exited { .. }))
        .count();
    let snapshot = portal
        .reconcile(u32::try_from(running).unwrap_or(u32::MAX))
        .await?;
    state
        .reported
        .retain(|id, _| snapshot.workers.iter().any(|w| w.session_id == *id));
    let pending_starts: HashSet<(Uuid, i64)> = snapshot
        .workers
        .iter()
        .filter(|w| w.desired_running)
        .map(|w| (w.session_id, w.generation))
        .collect();
    state.attempts.retain(|key, _| pending_starts.contains(key));

    let plan = reconcile::plan(&snapshot, &pods, &state.reported);
    for name in &plan.delete {
        if let Err(error) = cluster.delete(name).await {
            warn!("{error:#}");
        }
    }
    for spec in &plan.create {
        let key = (spec.session_id, spec.generation);
        let now = Instant::now();
        if !state.attempts.get(&key).is_none_or(|a| a.due(now)) {
            continue;
        }
        let outcome = start(portal, cluster, template, spec).await;
        if matches!(outcome, StartOutcome::Launched) {
            state.attempts.remove(&key);
            continue;
        }
        let attempts = state.attempts.entry(key).or_default();
        if let Some(mut status) = attempts.record(&outcome, now) {
            status.generation = spec.generation;
            report(portal, state, spec.session_id, status).await;
        }
    }
    for (session_id, status) in plan.report {
        report(portal, state, session_id, status).await;
    }

    let wanted: HashSet<String> = snapshot
        .workers
        .iter()
        .filter(|w| w.desired_running)
        .map(|w| pods::pod_name(w.session_id, w.generation))
        .collect();
    cluster
        .tidy_credentials(&cluster.observe().await?, &wanted)
        .await?;

    Ok(snapshot
        .restart_generation
        .filter(|generation| state.acknowledged_restart != Some(*generation)))
}

/// Claim with this generation's stored candidate, then start its pod. Every
/// step is safe to repeat: the candidate is read back, the claim is
/// idempotent for the same bearer, and an existing pod is reused.
async fn start(
    portal: &PortalClient,
    cluster: &Cluster,
    template: &WorkerTemplate,
    spec: &api::SharedWorkerSpec,
) -> StartOutcome {
    let session = spec.session_id;
    let candidate = match cluster.candidate_credential(spec).await {
        Ok(candidate) => candidate,
        Err(error) => {
            warn!(%session, "start failed: {error:#}");
            return StartOutcome::Failed;
        }
    };
    let launched = match portal.claim(session, spec.generation, &candidate).await {
        Ok(Ok(credential)) if credential.auth_token == candidate => {
            cluster.launch(template, spec).await
        }
        Ok(Ok(_)) => Err(anyhow::anyhow!(
            "Portal returned a different credential than the candidate"
        )),
        Ok(Err(refusal)) => {
            info!(%session, ?refusal, "claim refused");
            return StartOutcome::Refused(refusal);
        }
        Err(error) => Err(error),
    };
    match launched {
        Ok(()) => StartOutcome::Launched,
        Err(error) => {
            warn!(%session, "start failed: {error:#}");
            StartOutcome::Failed
        }
    }
}

async fn report(
    portal: &PortalClient,
    state: &mut State,
    session_id: Uuid,
    status: SharedWorkerStatus,
) {
    match portal.status(session_id, &status).await {
        // A refused status is about a generation Portal has moved past; the
        // next snapshot supersedes it, so it is not retried either.
        Ok(Ok(())) | Ok(Err(Refusal::Stale)) | Ok(Err(Refusal::Forbidden)) => {
            state.reported.insert(session_id, status);
        }
        Err(error) => warn!(%session_id, "status report failed: {error:#}"),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use clap::CommandFactory;

    /// `--version` prints the release version the images are tagged with.
    #[test]
    fn version_flag_reports_the_release_version() {
        let cli = Cli::command();
        assert_eq!(cli.get_name(), "agent-portal-controller");
        assert_eq!(cli.get_version(), Some(env!("PORTAL_VERSION")));
        let Err(error) = Cli::try_parse_from(["agent-portal-controller", "--version"]) else {
            panic!("--version must not parse as a command");
        };
        assert_eq!(error.kind(), clap::error::ErrorKind::DisplayVersion);
        assert_eq!(
            error.to_string().trim(),
            format!("agent-portal-controller {}", env!("PORTAL_VERSION"))
        );
    }

    fn phase(status: Option<SharedWorkerStatus>) -> Option<(SharedWorkerPhase, String)> {
        status.map(|s| (s.status, s.reason.unwrap()))
    }

    /// Transient start failures back off and report pending with a fixed
    /// label; only the last allowed failure reports failed.
    #[test]
    fn transient_start_failures_retry_with_backoff_before_failing() {
        let now = Instant::now();
        let mut attempts = Attempts::default();
        for n in 1..START_ATTEMPTS {
            assert_eq!(
                phase(attempts.record(&StartOutcome::Failed, now)),
                Some((SharedWorkerPhase::Pending, "start_retrying".into())),
                "failure {n}"
            );
            assert!(!attempts.due(now));
            assert!(attempts.due(now + start_backoff(n)));
        }
        assert_eq!(
            phase(attempts.record(&StartOutcome::Failed, now)),
            Some((SharedWorkerPhase::Failed, "start_failed".into()))
        );
        assert_eq!(start_backoff(1), START_RETRY);
        assert_eq!(start_backoff(2), START_RETRY * 2);
        assert_eq!(start_backoff(30), START_RETRY_MAX);
    }

    /// A claim Portal keeps refusing as stale for a generation fresh
    /// snapshots still want means the candidate was lost: reported failed
    /// after a bounded number of passes, never retried with another bearer.
    #[test]
    fn a_persistently_stale_claim_reports_a_lost_credential() {
        let now = Instant::now();
        let mut attempts = Attempts::default();
        let stale = StartOutcome::Refused(Refusal::Stale);
        for _ in 1..STALE_CLAIMS {
            assert_eq!(attempts.record(&stale, now), None);
            assert!(attempts.due(now));
        }
        assert_eq!(
            phase(attempts.record(&stale, now)),
            Some((SharedWorkerPhase::Failed, "credential_lost".into()))
        );
        assert!(!attempts.due(now));
    }

    /// A failure in between resets the stale count: only consecutive stale
    /// refusals mean the credential is gone.
    #[test]
    fn stale_claims_must_be_consecutive() {
        let now = Instant::now();
        let mut attempts = Attempts::default();
        let stale = StartOutcome::Refused(Refusal::Stale);
        for _ in 1..STALE_CLAIMS {
            attempts.record(&stale, now);
        }
        attempts.record(&StartOutcome::Failed, now);
        assert_eq!(attempts.record(&stale, now), None);
    }

    /// A forbidden claim reports nothing: the next snapshot drops the worker.
    #[test]
    fn a_forbidden_claim_reports_nothing() {
        let mut attempts = Attempts::default();
        let forbidden = StartOutcome::Refused(Refusal::Forbidden);
        assert_eq!(attempts.record(&forbidden, Instant::now()), None);
    }
}
