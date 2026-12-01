//! GCP Agent Platform sandbox provider.
//!
//! Sandboxes are `sandboxEnvironments` created under a durable reasoning engine and reached from
//! outside the guest through the `:execute` proxy, which forwards one request to the agent's
//! `POST /` envelope and returns its body verbatim. So every command, file operation and health
//! check is one envelope over that proxy, and the lifecycle verbs are long-running operations
//! polled to completion.

use std::collections::{BTreeMap, VecDeque};
use std::sync::Arc;
use std::time::Duration;

use async_trait::async_trait;
use base64::engine::general_purpose::STANDARD as BASE64;
use base64::Engine as _;
use futures::stream::{self, BoxStream};
use serde::Deserialize;
use serde_json::json;
use tracing::warn;

use crate::error::{ErrorData, Result};
use crate::traits::{
    Binding, CommandOutput, CreateSandboxRequest, InteractiveCommand, JobError, JobExit, JobPoll,
    JobStart, PreviewCapability, ResolvedSandbox, RunCommandRequest, Sandbox, SandboxInstance,
    SandboxState,
};
use alien_core::{SandboxCapabilities, SandboxEgress};
use alien_error::{AlienError, Context, ContextError};
use alien_gcp_clients::gcp::agent_platform::{
    AgentPlatformApi, AgentPlatformErrorData, EgressControlConfig, SandboxCreateRequest,
    SandboxEnvironment, SandboxSnapshot,
};
use alien_gcp_clients::gcp::longrunning::{Operation, OperationResult};

/// The envelope protocol version this provider speaks. It matches the agent's `PROTOCOL_VERSION`;
/// a peer that answers a different one is refused rather than guessed at.
const AGENT_PROTOCOL_VERSION: u32 = 1;

/// The proxy holds one `:execute` request open for roughly this long, so a command whose deadline
/// is within it runs synchronously and anything longer is detached as a job and polled. Set below
/// the measured ceiling, because a command that overruns a synchronous execute is lost, where an
/// overrun job is still reachable by a later poll.
const MAX_SYNCHRONOUS_TIMEOUT: Duration = Duration::from_secs(30);

/// Longest sandbox id this provider will place in a proxy URL. A bound on what is handed back to a
/// caller, not on what the API mints — the names seen are far shorter.
const MAX_SANDBOX_ID: usize = 63;

/// Encoded reply bytes each output stream (stdout, stderr) may take in one `:execute` reply on GCP,
/// sent to the agent as `replyBudget`. A synchronous command keeps the first frames that fit and is
/// marked truncated; a job's poll returns that much per call and the rest on the next.
///
/// Agent Platform's `:execute` refuses a reply above `GCP_REPLY_LIMIT_BYTES` (HTTP 400
/// `FAILED_PRECONDITION`, "Response size too large"). A byte of output is base64-encoded twice on
/// the way (in the agent's frame, then in the reply's `outputs` data), and every line is its own
/// frame with its own JSON, so the agent charges each frame its encoded cost rather than counting
/// raw bytes. Two streams at this budget come to at most 1.6 MB of the 2.0 MB limit, leaving room
/// for the terminal frame and a job poll's envelope. This is the one number to change if the limit
/// moves. In large frames it keeps about 450 KB of raw output per stream.
pub const GCP_STREAM_REPLY_BUDGET: usize = 800_000;

/// Raw bytes of a file one `readFile` call asks for. The reply carries them base64-encoded in the
/// agent's JSON, which the transport base64-encodes again, so 900 KB of file is about 1.6 MB on
/// the wire, under `GCP_REPLY_LIMIT_BYTES`. A larger file is read in pages of this size.
pub const GCP_READ_PAGE_BYTES: usize = 900_000;

/// The size above which `:execute` has been measured to refuse a reply; a test keeps the worst
/// reply under it.
#[cfg(test)]
const GCP_REPLY_LIMIT_BYTES: usize = 2_000_000;

/// How long a created sandbox has to reach `STATE_RUNNING`, and how often that is checked.
const SANDBOX_READY_ATTEMPTS: u32 = 150;
const SANDBOX_READY_INTERVAL: Duration = Duration::from_secs(2);

/// How long `create` keeps probing a RUNNING sandbox's agent, and how often. The proxy answers
/// `Bad Gateway` for a few seconds after RUNNING while the container starts listening.
#[cfg(not(test))]
const AGENT_READY_TIMEOUT: Duration = Duration::from_secs(60);
#[cfg(not(test))]
const AGENT_READY_POLL: Duration = Duration::from_secs(1);
// A unit test's mock answers at once, so the budget only decides how long it takes to say no.
#[cfg(test)]
const AGENT_READY_TIMEOUT: Duration = Duration::from_millis(50);
#[cfg(test)]
const AGENT_READY_POLL: Duration = Duration::from_millis(5);

/// How long a lifecycle operation (`create`, `:snapshot`) is polled before it
/// is reported incomplete rather than waited on forever.
const OPERATION_POLL_ATTEMPTS: u32 = 150;
const OPERATION_POLL_INTERVAL: Duration = Duration::from_secs(2);

/// How long `pause` and `resume` poll the sandbox record for the state they wait for, and how
/// often. A pause or resume takes 6 to 9 seconds in practice; the budget leaves room for a slow one.
const LIFECYCLE_POLL_ATTEMPTS: u32 = 60;
#[cfg(not(test))]
const LIFECYCLE_POLL_INTERVAL: Duration = Duration::from_secs(2);
#[cfg(test)]
const LIFECYCLE_POLL_INTERVAL: Duration = Duration::from_millis(5);

/// How long `terminate` polls the sandbox to `not-found`, turning an accepted delete into a
/// confirmed one.
const TERMINATE_POLL_ATTEMPTS: u32 = 30;
const TERMINATE_POLL_INTERVAL: Duration = Duration::from_secs(2);

/// How often a detached job is polled for new output.
const JOB_POLL_INTERVAL: Duration = Duration::from_secs(1);

/// The grace a job's poll loop allows past the command's own deadline before it cancels the job:
/// the agent kills the command at the deadline and the next poll reports it, and this covers the
/// round trips to observe that.
const JOB_POLL_GRACE: Duration = Duration::from_secs(15);

/// How long after a keyed sandbox is requested another one for the same key can still appear in the
/// list, and so how long a caller keeps a sandbox's fate open before it is decided.
///
/// A sandbox is listed only once its create has finished. Measured against a real engine: 20
/// creates took 2.9 to 6.7 seconds (median 3.5) from the request to the sandbox first showing in
/// the display-name list, and a cold one took 8.8. After this long from its request, every sandbox
/// that is older than a given one is therefore in the list, so the oldest sandbox in a list taken
/// then is the oldest there will ever be, and it never yields to another.
///
/// A creating caller decides this long after its own create call returned (so a key's first
/// create costs the create plus this); a caller that arrives while the oldest sandbox for the key
/// is younger than this waits out the rest of it, plus [`CLOCK_SKEW_ALLOWANCE`], before handing
/// that sandbox out.
const CONTENTION_WINDOW: Duration = Duration::from_secs(15);

/// How far this host's clock may run ahead of Google's and still keep the arriving caller's wait
/// long enough. That wait compares this host's clock with the sandbox's `createTime`, which is
/// Google's; a host that is ahead would see the window as over early. Hosts are assumed to be
/// NTP-synced; the creating caller's own wait is measured on one clock and needs no allowance.
const CLOCK_SKEW_ALLOWANCE: Duration = Duration::from_secs(5);

/// Tries of the list that decides a keyed create, and the pause between them.
const RECHECK_ATTEMPTS: u32 = 4;
#[cfg(not(test))]
const RECHECK_BACKOFF: Duration = Duration::from_secs(2);
#[cfg(test)]
const RECHECK_BACKOFF: Duration = Duration::from_millis(5);

const CREATE: &str = "sandbox.create";
const GET: &str = "sandbox.get";
const GET_OR_CREATE: &str = "sandbox.getOrCreate";
const RUN_COMMAND: &str = "sandbox.runCommand";
const JOB_START: &str = "sandbox.jobStart";
const JOB_POLL: &str = "sandbox.jobPoll";
const READ_FILE: &str = "sandbox.readFile";
const JOB_CANCEL: &str = "sandbox.jobCancel";
const TERMINATE: &str = "sandbox.terminate";
/// Where `pause` leaves the generation the sandbox had, inside the sandbox. A resume reads it back,
/// so a pause in one process and a resume in another compare the same two things. A replaced
/// container starts from its image and has no such file.
///
/// Written by a command rather than through the file API: the agent places every file path inside
/// the session root, which is the workload's own folder, where a `git clean` or a tidy-up of the
/// working tree would delete it and read as lost memory. `/dev/shm` is memory itself, so the file
/// is kept exactly when the memory is; `/tmp` is the fallback for an image without it.
const PAUSE_MARKER_DIRS: [&str; 2] = ["/dev/shm", "/tmp"];
const PAUSE_MARKER_NAME: &str = ".alien-pause-generation";
const PAUSE: &str = "sandbox.pause";
const RESUME: &str = "sandbox.resume";

/// The generation of a sandbox whose live container identity was not established: a state with no
/// reachable agent, or a bulk `list` that does not probe each sandbox. Never a value
/// `generation_from_boot_id` returns, so a real identity is always distinguishable from an
/// unprobed one.
const NO_GENERATION: u64 = 0;

/// A single health probe is bounded to this, because the client sets no per-request timeout and an
/// agent that accepts the connection but never answers would otherwise hang `get()` and `create()`
/// forever. Set above the proxy's ~30s synchronous window (see `MAX_SYNCHRONOUS_TIMEOUT`) rather
/// than tight to the round trip: too tight reports a healthy sandbox unreachable, and
/// `get_or_create` then provisions a fresh sandbox and loses the caller's filesystem — the failure
/// this task exists to prevent — where too loose only delays an already-broken sandbox.
const AGENT_PROBE_BUDGET: Duration = Duration::from_secs(60);

/// Maps a declared egress mode onto the template's `egressControlConfig`, or refuses one the API
/// cannot express.
///
/// `internetAccess` is a single boolean, so `AllowDomains` has no representation and is refused
/// rather than approximated into `allow` (which would open more than was asked) or `deny` (which
/// would close a caller out of hosts it named). Not called by the runtime verbs — the template is
/// pre-created — but this is the mapping the template controller uses, kept beside the provider so
/// the two agree on what a mode means. `sandbox_label` names the offending sandbox in the refusal.
pub fn egress_control_config(
    sandbox_label: &str,
    egress: &SandboxEgress,
) -> Result<EgressControlConfig> {
    let Some(internet_access) = egress.internet_access_switch() else {
        return Err(AlienError::new(ErrorData::InvalidInput {
            operation_context: "sandbox.template".to_string(),
            details: format!(
                "sandbox '{sandbox_label}' asked for domain-scoped egress, which Agent \
                 Platform cannot express; it offers only 'allow' (open) and 'deny' (closed)"
            ),
            field_name: Some("egress".to_string()),
        }));
    };

    Ok(EgressControlConfig {
        internet_access: Some(internet_access),
        network_attachment: None,
        extra: Default::default(),
    })
}

/// Where the agent's loopback forwarder listens in the guest once it has its gateway replicas
/// (`alien-sandbox-agent` `proxy_failover::CONTROL_CHANNEL_LISTEN`); commands' proxy variables
/// point here.
const PROXY_LOOPBACK: &str = "127.0.0.1:18128";

/// How long before its expiry a cached proxy credential is replaced.
const PROXY_TOKEN_REFRESH_MARGIN_SECONDS: i64 = 60;

/// The deployment's egress gateway as this provider reaches it: the manager that mints sandbox
/// identities and writes their records, and the replica addresses the agent's forwarder dials.
#[derive(Debug, Clone)]
struct GatewayEgress {
    manager: Arc<crate::sandbox_egress::SandboxEgressManager>,
    /// `ip:port` of every gateway replica, on the port sandboxes dial.
    replicas: Vec<String>,
}

/// A minted proxy credential and when it stops working.
#[derive(Clone)]
struct CachedProxyToken {
    token: String,
    expires_at: i64,
}

impl std::fmt::Debug for CachedProxyToken {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("CachedProxyToken")
            .field("expires_at", &self.expires_at)
            .finish_non_exhaustive()
    }
}

/// A Sandbox backed by the Vertex AI Agent Platform.
#[derive(Debug)]
pub struct GcpAgentPlatformSandbox {
    egress: Option<alien_core::SandboxEgress>,
    /// Set when the declaration is `internet`: every sandbox leaves through the deployment's
    /// gateway, and this provider writes its records and tells the agent where the replicas are.
    gateway: Option<GatewayEgress>,
    default_policy: Option<alien_core::EgressPolicy>,
    proxy_tokens: std::sync::Mutex<std::collections::HashMap<String, CachedProxyToken>>,
    /// What each sandbox's agent reported about its trust bundle: where it is, or none.
    ca_paths: std::sync::Mutex<std::collections::HashMap<String, Option<String>>>,
    client: Arc<dyn AgentPlatformApi>,
    /// Bare reasoning-engine id the client interpolates into its paths. The binding may carry a
    /// full resource name, so it is reduced to its last segment once, here.
    engine: String,
    /// Template every sandbox is cut from, as a resource name the create body carries unchanged.
    template: String,
    /// Sandbox lifetime in seconds, from the declaration; absent takes the service default.
    max_lifetime_seconds: Option<u32>,
    /// Mints the edge credential preview requests carry. Absent until the deployment supplies the
    /// signing identity, which is when preview becomes available.
    preview_signer: Option<Arc<dyn EdgeTokenSigner>>,
    /// Ports the declaration names for preview; any other is refused before a call is spent.
    preview_ports: Vec<u16>,
    /// `address:port` of the deployment's private endpoint, when the template has private ingress.
    /// Interactive commands reach the agent there over plain HTTP, as `:execute` does through
    /// `PrivateIngressClient`; without it they use the sandbox's own edge host over HTTPS.
    private_endpoint: Option<String>,
    /// Carries interactive commands. No total timeout: a command's stream lasts as long as it runs.
    edge_http: reqwest::Client,
    /// Granted capabilities, per sandbox and port. Only the grant is cached: the routing token
    /// and edge credential are short-lived and read fresh for every call.
    grants: std::sync::Mutex<std::collections::HashMap<(String, u16), CachedGrant>>,
}

/// An edge credential with less than this left is signed again, so a keystroke costs no IAM call
/// and a command that outlives one credential keeps going.
const EDGE_REFRESH_MARGIN_SECONDS: i64 = 60;

/// One sandbox's agent, reached through the sandbox edge for as long as an interactive command
/// runs. Every request carries the edge credential, the sandbox's routing token and the agent's
/// port, the same three headers preview sends.
struct GcpEdgeAgent {
    http: reqwest::Client,
    /// Read again with each new credential: the routing token is short-lived.
    client: Arc<dyn AgentPlatformApi>,
    engine: String,
    sandbox_id: String,
    /// `address:port` of the private endpoint, when the template has one (plain HTTP).
    private_endpoint: Option<String>,
    signer: Arc<dyn EdgeTokenSigner>,
    /// The target in use, kept until shortly before the credential ends.
    edge: tokio::sync::Mutex<Option<EdgeTarget>>,
}

/// What one edge request needs, valid until `expires_at` (the edge credential's end).
#[derive(Clone)]
struct EdgeTarget {
    /// Scheme and authority, no trailing slash.
    base: String,
    routing_token: String,
    jwt: String,
    expires_at: i64,
}

impl GcpEdgeAgent {
    /// Where to send a request and with what: the credential signed again, and the host and
    /// routing token read again, once less than the refresh margin is left.
    async fn target(&self) -> Result<EdgeTarget> {
        let mut edge = self.edge.lock().await;
        let now = chrono::Utc::now().timestamp();
        if let Some(target) = edge.as_ref() {
            if target.expires_at - now > EDGE_REFRESH_MARGIN_SECONDS {
                return Ok(target.clone());
            }
        }
        let unreachable = |reason: &str| {
            AlienError::new(ErrorData::SandboxUnreachable {
                operation: super::agent_protocol::RUN_INTERACTIVE.to_string(),
                reason: reason.to_string(),
            })
        };
        let sandbox = self
            .client
            .get_sandbox(&self.engine, &self.sandbox_id)
            .await
            .context(ErrorData::SandboxUnreachable {
                operation: super::agent_protocol::RUN_INTERACTIVE.to_string(),
                reason: "the Agent Platform API did not answer a sandbox read".to_string(),
            })?;
        let connection = sandbox.connection_info.as_ref();
        let base = match &self.private_endpoint {
            Some(endpoint) => format!("http://{endpoint}"),
            None => format!(
                "https://{}",
                connection
                    .and_then(|info| info.load_balancer_hostname.clone())
                    .ok_or_else(|| unreachable("the sandbox has no edge host yet"))?
            ),
        };
        let routing_token = connection
            .and_then(|info| info.routing_token.clone())
            .ok_or_else(|| unreachable("the sandbox has no routing token yet"))?;
        let signed = self.signer.sign().await?;
        let target = EdgeTarget {
            base,
            routing_token,
            jwt: signed.jwt,
            expires_at: signed.expires_at,
        };
        *edge = Some(target.clone());
        Ok(target)
    }
}

impl std::fmt::Debug for GcpEdgeAgent {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("GcpEdgeAgent")
            .field("sandbox_id", &self.sandbox_id)
            .finish_non_exhaustive()
    }
}

#[async_trait]
impl super::interactive::BoundAgent for GcpEdgeAgent {
    async fn request(
        &self,
        method: reqwest::Method,
        path: &str,
    ) -> Result<reqwest::RequestBuilder> {
        let target = self.target().await?;
        Ok(self
            .http
            .request(method, format!("{}{path}", target.base))
            .bearer_auth(target.jwt)
            .header("X-Sandbox-Routing-Token", target.routing_token)
            .header(
                "X-Sandbox-Port",
                alien_core::sandbox_image::AGENT_PORT.to_string(),
            ))
    }

    fn provider(&self) -> &'static str {
        "gcp-agent-platform"
    }
}

/// Mints the credential the sandbox edge requires on every ingress request: a JWT signed by a
/// service account that may execute against the engine.
///
/// It is not scoped to a port: the edge routes it to any declared port, the agent's included, and
/// Google accepts it for `:execute`. Holding one is command access, so preview on GCP is owner
/// access and the agent's per-port capability is a second check, never the boundary.
#[async_trait]
pub trait EdgeTokenSigner: Send + Sync + std::fmt::Debug {
    async fn sign(&self) -> Result<SignedEdgeToken>;
}

/// An edge credential and when it stops working. Never log it.
pub struct SignedEdgeToken {
    pub jwt: String,
    /// Unix seconds.
    pub expires_at: i64,
}

impl std::fmt::Debug for SignedEdgeToken {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("SignedEdgeToken")
            .field("jwt", &"<redacted>")
            .field("expires_at", &self.expires_at)
            .finish()
    }
}

#[derive(Debug, Clone)]
struct CachedGrant {
    capability: String,
    expires_at: i64,
}

/// A cached grant with less than this left is asked for again.
const GRANT_REFRESH_MARGIN_SECONDS: i64 = 30;

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct PreviewGrantReply {
    capability: String,
    expires_at: i64,
}

/// Audience the sandbox edge requires on its ingress JWT.
const EDGE_JWT_AUDIENCE: &str = "https://aiplatform.googleapis.com/";
/// Lifetime of a minted edge JWT. Kept short: it is minted per call and never cached.
const EDGE_JWT_LIFETIME_SECONDS: i64 = 300;

/// Signs the edge JWT with the deployment service account's managed key through IAM Credentials,
/// so no key file exists anywhere.
#[derive(Debug)]
pub struct IamEdgeTokenSigner {
    iam: Arc<dyn alien_gcp_clients::gcp::iam::IamApi>,
    service_account: String,
}

impl IamEdgeTokenSigner {
    pub fn new(
        iam: Arc<dyn alien_gcp_clients::gcp::iam::IamApi>,
        service_account: impl Into<String>,
    ) -> Self {
        Self {
            iam,
            service_account: service_account.into(),
        }
    }

    fn claims(&self, now: i64) -> String {
        json!({
            "iat": now,
            "exp": now + EDGE_JWT_LIFETIME_SECONDS,
            "iss": self.service_account,
            "sub": self.service_account,
            "nonce": uuid::Uuid::new_v4().as_u128() % 1_000_000_000 + 1,
            "aud": EDGE_JWT_AUDIENCE,
        })
        .to_string()
    }
}

#[async_trait]
impl EdgeTokenSigner for IamEdgeTokenSigner {
    async fn sign(&self) -> Result<SignedEdgeToken> {
        let now = chrono::Utc::now().timestamp();
        let request = alien_gcp_clients::gcp::iam::SignJwtRequest {
            payload: self.claims(now),
        };
        let response = self
            .iam
            .sign_jwt(self.service_account.clone(), request)
            .await
            .context(ErrorData::Other {
                message: "Failed to sign the sandbox edge credential".to_string(),
            })?;
        Ok(SignedEdgeToken {
            jwt: response.signed_jwt,
            expires_at: now + EDGE_JWT_LIFETIME_SECONDS,
        })
    }
}

impl GcpAgentPlatformSandbox {
    async fn delete_until_gone(&self, sandbox_id: &str) -> Result<()> {
        Self::checked_sandbox_id(TERMINATE, sandbox_id)?;
        // Accepted, not completed: the client returns before the sandbox is gone. Returning here
        // would report containment while the code may still run, which is the whole point of
        // terminate — so the delete is confirmed by polling to not-found.
        // A sandbox that is already gone is the state terminate exists to reach, so not-found is
        // success. Narrowed to exactly that: mapping any failure to `Ok` would report containment
        // for a sandbox another deployment owns and this one was refused.
        if let Err(error) = self.client.delete_sandbox(&self.engine, sandbox_id).await {
            if !is_not_found(&error) {
                return Err(error.context(ErrorData::SandboxUnreachable {
                    operation: TERMINATE.to_string(),
                    reason: format!("the delete of sandbox '{sandbox_id}' was not accepted"),
                }));
            }
            return Ok(());
        }

        for _ in 0..TERMINATE_POLL_ATTEMPTS {
            match self.client.get_sandbox(&self.engine, sandbox_id).await {
                Err(error) if is_not_found(&error) => return Ok(()),
                // A read that fails is not a sandbox that is gone, and one throttled response must
                // not end the poll: the attempt budget decides.
                Err(error) => {
                    warn!(sandbox = %sandbox_id, %error, "could not confirm a sandbox is gone")
                }
                Ok(_) => {}
            }
            tokio::time::sleep(TERMINATE_POLL_INTERVAL).await;
        }

        Err(AlienError::new(ErrorData::SandboxUnreachable {
            operation: TERMINATE.to_string(),
            reason: format!(
                "deletion of '{sandbox_id}' was accepted but the sandbox was still present after \
                 {}s; it may still be running",
                TERMINATE_POLL_ATTEMPTS as u64 * TERMINATE_POLL_INTERVAL.as_secs()
            ),
        }))
    }

    /// Drops every cached grant of one sandbox.
    fn forget_grants(&self, sandbox_id: &str) {
        self.grants
            .lock()
            .expect("grant cache lock")
            .retain(|(sandbox, _), _| sandbox != sandbox_id);
    }

    /// Enables preview: every request to the sandbox's edge carries a JWT this signer mints.
    pub fn with_preview_signer(mut self, signer: Arc<dyn EdgeTokenSigner>) -> Self {
        self.preview_signer = Some(signer);
        self
    }

    /// Configures preview from a binding: its declared ports and, when setup created one, the
    /// signing identity. One place for every resolution path, so a binding that carries both can
    /// mint a grant wherever it came from.
    pub fn with_preview_from_binding(
        mut self,
        preview_ports: Vec<u16>,
        preview_service_account: Option<alien_core::bindings::BindingValue<String>>,
        binding_name: &str,
        iam: Arc<dyn alien_gcp_clients::gcp::iam::IamApi>,
    ) -> Result<Self> {
        self.preview_ports = preview_ports;
        if let Some(account) = preview_service_account {
            let account = account
                .into_value(binding_name, "previewServiceAccount")
                .context(ErrorData::config_invalid(
                binding_name,
                "Failed to resolve previewServiceAccount from the Agent Platform sandbox binding",
            ))?;
            self.preview_signer = Some(Arc::new(IamEdgeTokenSigner::new(iam, account)));
        }
        Ok(self)
    }

    /// The ports the declaration names for preview. The agent is told them with every grant.
    pub fn with_preview_ports(mut self, ports: Vec<u16>) -> Self {
        self.preview_ports = ports;
        self
    }

    /// Supplies the declaration carried by the resolved binding.
    pub fn with_egress(mut self, egress: Option<alien_core::SandboxEgress>) -> Self {
        self.egress = egress;
        self
    }

    /// Routes every sandbox's outbound traffic through the deployment's gateway. `replicas` are the
    /// gateway VMs on the port that crosses from Agent Platform's tenant into the VPC, which setup
    /// recorded in the binding.
    pub fn with_egress_gateway(
        mut self,
        manager: Arc<crate::sandbox_egress::SandboxEgressManager>,
        replicas: Vec<String>,
        default_policy: Option<alien_core::EgressPolicy>,
    ) -> Self {
        self.gateway = Some(GatewayEgress { manager, replicas });
        self.default_policy = default_policy;
        self
    }

    /// The policy a create or update runs under: the caller's, else the resource default, else
    /// `internet`, checked against the declaration like on every backend.
    fn gateway_policy(
        &self,
        requested: Option<&alien_core::EgressPolicy>,
    ) -> Result<alien_core::EgressPolicy> {
        let policy = requested
            .or(self.default_policy.as_ref())
            .cloned()
            .unwrap_or(alien_core::EgressPolicy::Internet);
        super::egress::validate(&policy, self.egress_declaration())?;
        Ok(policy)
    }

    /// When the sandbox stops, as a Unix time: the deadline a proxy credential is bounded by.
    async fn sandbox_deadline(&self, operation: &str, sandbox_id: &str) -> Result<i64> {
        let sandbox = self
            .read_sandbox(operation, sandbox_id)
            .await?
            .ok_or_else(|| {
                AlienError::new(ErrorData::SandboxCommandFailed {
                    failure: "sandboxGone".to_string(),
                    reason: format!("{operation}: the sandbox does not exist"),
                })
            })?;
        sandbox
            .expire_time
            .as_deref()
            .and_then(|time| chrono::DateTime::parse_from_rfc3339(time).ok())
            .map(|time| time.timestamp())
            .ok_or_else(|| {
                AlienError::new(ErrorData::UnexpectedResponseFormat {
                    provider: "gcp-agent-platform".to_string(),
                    binding_name: operation.to_string(),
                    field: "expireTime".to_string(),
                    response_json: "the sandbox has no expiry to bound its proxy credential"
                        .to_string(),
                })
            })
    }

    /// Writes a new sandbox's gateway record, then tells its agent the gateway replicas, so the
    /// sandbox can reach exactly what the policy allows and nothing before that.
    async fn bring_up_gateway(
        &self,
        sandbox_id: &str,
        policy: &alien_core::EgressPolicy,
    ) -> Result<()> {
        let Some(gateway) = &self.gateway else {
            return Ok(());
        };
        let expires_at = self.sandbox_deadline(CREATE, sandbox_id).await?;
        gateway
            .manager
            .create(sandbox_id, policy, expires_at)
            .await?;
        // The sandbox's own CA, so HTTPS to a host with a credential rule verifies. A gateway that
        // predates per-sandbox credentials has none to give.
        let ca = gateway.manager.sandbox_ca(sandbox_id).await?;
        self.execute_op(
            sandbox_id,
            CREATE,
            egress_proxy_envelope(&gateway.replicas, ca.as_deref()),
        )
        .await?;
        Ok(())
    }

    /// Adds the proxy variables to a command's environment: until the sandbox's gateway record
    /// and the agent's forwarder exist a command gets none, and the sandbox's own outbound path
    /// is closed besides.
    async fn with_proxy_env(
        &self,
        sandbox_id: &str,
        mut request: RunCommandRequest,
    ) -> Result<RunCommandRequest> {
        let Some(gateway) = &self.gateway else {
            return Ok(request);
        };
        let now = chrono::Utc::now().timestamp();
        let cached = self
            .proxy_tokens
            .lock()
            .expect("proxy token cache lock")
            .get(sandbox_id)
            .filter(|cached| cached.expires_at - now > PROXY_TOKEN_REFRESH_MARGIN_SECONDS)
            .cloned();
        let token = match cached {
            Some(cached) => cached.token,
            None => {
                let expires_at = self.sandbox_deadline(RUN_COMMAND, sandbox_id).await?;
                let token = gateway
                    .manager
                    .mint_identity(sandbox_id, expires_at)
                    .await?;
                let mut cache = self.proxy_tokens.lock().expect("proxy token cache lock");
                cache.retain(|_, cached| cached.expires_at > now);
                cache.insert(
                    sandbox_id.to_string(),
                    CachedProxyToken {
                        token: token.clone(),
                        expires_at,
                    },
                );
                token
            }
        };
        for (name, value) in proxy_environment(&token) {
            request.env.insert(name, value);
        }
        if let Some(path) = self.agent_ca_path(sandbox_id).await? {
            for (name, value) in ca_environment(&path) {
                request.env.insert(name, value);
            }
        }
        Ok(request)
    }

    /// Where the agent installed the sandbox's trust bundle, or `None` when it has not (an agent
    /// that predates it, or a gateway with no per-sandbox CA). Asked of the agent itself, so any
    /// process that holds the sandbox gets the same answer; the answer is kept.
    async fn agent_ca_path(&self, sandbox_id: &str) -> Result<Option<String>> {
        if let Some(known) = self
            .ca_paths
            .lock()
            .expect("ca path cache lock")
            .get(sandbox_id)
        {
            return Ok(known.clone());
        }
        let body = self
            .execute_op(
                sandbox_id,
                RUN_COMMAND,
                json!({ "v": AGENT_PROTOCOL_VERSION, "op": "health" }),
            )
            .await?;
        #[derive(Deserialize)]
        #[serde(rename_all = "camelCase")]
        struct Health {
            egress_ca_path: Option<String>,
        }
        let path = serde_json::from_slice::<Health>(&body)
            .ok()
            .and_then(|health| health.egress_ca_path);
        // The bundle is installed during create, before any command, so the answer does not change.
        self.ca_paths
            .lock()
            .expect("ca path cache lock")
            .insert(sandbox_id.to_string(), path.clone());
        Ok(path)
    }

    /// The `ttl` a create is sent with: what the caller asked for, never above what the
    /// declaration allows.
    fn lifetime_seconds(&self, timeout_ms: Option<u64>, operation: &str) -> Result<Option<u32>> {
        match timeout_ms {
            Some(timeout_ms) => {
                super::requested_lifetime_seconds(timeout_ms, self.max_lifetime_seconds, operation)
                    .map(Some)
            }
            None => Ok(self.max_lifetime_seconds),
        }
    }

    /// Builds a provider bound to one engine and template.
    ///
    /// The engine is normalised to its last path segment because the client builds the full
    /// resource path itself; passing the whole name would double it and address nothing.
    pub fn new(
        client: Arc<dyn AgentPlatformApi>,
        engine: String,
        template: String,
        max_lifetime_seconds: Option<u32>,
    ) -> Self {
        let engine = engine.rsplit('/').next().unwrap_or(&engine).to_string();
        Self {
            egress: None,
            gateway: None,
            default_policy: None,
            proxy_tokens: Default::default(),
            ca_paths: Default::default(),
            client,
            engine,
            template,
            max_lifetime_seconds,
            preview_signer: None,
            preview_ports: Vec::new(),
            private_endpoint: None,
            edge_http: reqwest::Client::new(),
            grants: Default::default(),
        }
    }

    /// Tells interactive commands to reach sandboxes through the deployment's private endpoint.
    pub fn with_private_endpoint(mut self, endpoint: impl Into<String>) -> Self {
        self.private_endpoint = Some(endpoint.into());
        self
    }

    /// The engine id sent to the client. Exists so a test can prove the binding's full resource
    /// name was reduced to a bare segment — a doubled path is invisible against the mock otherwise.
    #[cfg(test)]
    pub(crate) fn engine(&self) -> &str {
        &self.engine
    }

    fn unsupported(&self, capability: &str, reason: &str) -> AlienError<ErrorData> {
        AlienError::new(ErrorData::OperationNotSupported {
            operation: capability.to_string(),
            reason: reason.to_string(),
        })
    }

    /// Sends `:pause` and waits for the operation. A second pause that loses the race for the
    /// first one's `:pause` is not a failure when the sandbox is on its way to paused.
    async fn request_pause(&self, sandbox_id: &str) -> Result<()> {
        match self.client.pause_sandbox(&self.engine, sandbox_id).await {
            Ok(started) => self.await_operation(PAUSE, started).await.map(|_| ()),
            Err(error) => {
                let raced = self
                    .read_sandbox(PAUSE, sandbox_id)
                    .await?
                    .is_some_and(|s| {
                        matches!(s.state.as_deref(), Some("STATE_PAUSING" | "STATE_PAUSED"))
                    });
                if raced {
                    return Ok(());
                }
                Err(error.context(ErrorData::SandboxCommandFailed {
                    failure: "pauseFailed".to_string(),
                    reason: format!("{PAUSE}: sandbox '{sandbox_id}' could not be paused"),
                }))
            }
        }
    }

    /// True once the sandbox reads `STATE_PAUSED` and still does one settle later. False when it
    /// is found running or resuming: something woke it, and the caller pauses it again.
    async fn paused_and_holding(&self, sandbox_id: &str) -> Result<bool> {
        for attempt in 0..LIFECYCLE_POLL_ATTEMPTS {
            if attempt > 0 {
                tokio::time::sleep(LIFECYCLE_POLL_INTERVAL).await;
            }
            let state = self.state_for_pause(sandbox_id).await?;
            match state.as_deref() {
                Some("STATE_PAUSED") => {
                    tokio::time::sleep(LIFECYCLE_POLL_INTERVAL).await;
                    let again = self.state_for_pause(sandbox_id).await?;
                    return Ok(again.as_deref() == Some("STATE_PAUSED"));
                }
                Some("STATE_PAUSING") => {}
                other => {
                    if sandbox_state(PAUSE, other)? == SandboxState::Terminated {
                        return Err(AlienError::new(ErrorData::SandboxCommandFailed {
                            failure: "sandboxTerminated".to_string(),
                            reason: format!(
                                "{PAUSE}: sandbox '{sandbox_id}' reached a terminal state"
                            ),
                        }));
                    }
                    return Ok(false);
                }
            }
        }
        Err(AlienError::new(ErrorData::SandboxUnreachable {
            operation: PAUSE.to_string(),
            reason: format!(
                "sandbox '{sandbox_id}' was not STATE_PAUSED after {}s",
                LIFECYCLE_POLL_ATTEMPTS as u64 * LIFECYCLE_POLL_INTERVAL.as_secs()
            ),
        }))
    }

    async fn state_for_pause(&self, sandbox_id: &str) -> Result<Option<String>> {
        match self.read_sandbox(PAUSE, sandbox_id).await? {
            Some(sandbox) => Ok(sandbox.state),
            None => Err(AlienError::new(ErrorData::SandboxCommandFailed {
                failure: "sandboxGone".to_string(),
                reason: format!("{PAUSE}: sandbox '{sandbox_id}' does not exist"),
            })),
        }
    }

    /// Polls the sandbox record until the API reports `wanted`, so a lifecycle call returns when
    /// the sandbox is in the state the caller asked for and not when the service accepted the call.
    async fn wait_for_state(&self, operation: &str, sandbox_id: &str, wanted: &str) -> Result<()> {
        for attempt in 0..LIFECYCLE_POLL_ATTEMPTS {
            if attempt > 0 {
                tokio::time::sleep(LIFECYCLE_POLL_INTERVAL).await;
            }
            let Some(sandbox) = self.read_sandbox(operation, sandbox_id).await? else {
                return Err(AlienError::new(ErrorData::SandboxCommandFailed {
                    failure: "sandboxGone".to_string(),
                    reason: format!("{operation}: sandbox '{sandbox_id}' does not exist"),
                }));
            };
            let state = sandbox.state.as_deref();
            if state == Some(wanted) {
                return Ok(());
            }
            if sandbox_state(operation, state)? == SandboxState::Terminated {
                return Err(AlienError::new(ErrorData::SandboxCommandFailed {
                    failure: "sandboxTerminated".to_string(),
                    reason: format!("{operation}: sandbox '{sandbox_id}' reached a terminal state"),
                }));
            }
        }
        Err(AlienError::new(ErrorData::SandboxUnreachable {
            operation: operation.to_string(),
            reason: format!(
                "sandbox '{sandbox_id}' was not {wanted} after {}s",
                LIFECYCLE_POLL_ATTEMPTS as u64 * LIFECYCLE_POLL_INTERVAL.as_secs()
            ),
        }))
    }

    /// Reads a sandbox by the id Google minted, and probes its agent.
    async fn get_by_id(&self, sandbox_id: &str) -> Result<Option<SandboxInstance>> {
        let Some(sandbox) = self.read_sandbox(GET, sandbox_id).await? else {
            return Ok(None);
        };

        let state = sandbox_state(GET, sandbox.state.as_deref())?;
        // Only a running sandbox carries a reachable agent, and a state read is not health: a
        // running record whose agent does not answer is not reported as usable. A non-running
        // sandbox has no live container to identify, so it carries no generation.
        let generation = if state == SandboxState::Running {
            self.probe_agent(GET, sandbox_id).await?
        } else {
            NO_GENERATION
        };

        Ok(Some(SandboxInstance {
            sandbox_id: sandbox_id.to_string(),
            state,
            generation,
        }))
    }

    /// A sandbox `get_or_create` can hand back for an id: running, or one that is coming up and is
    /// waited for. `None` means a fresh sandbox should serve instead.
    async fn reach(&self, id: &str) -> Result<Option<SandboxInstance>> {
        // A running, reachable sandbox is handed back; anything else is served by a fresh
        // sandbox rather than by destroying one this call did not create, which may be
        // another revision's.
        match self.get_by_id(id).await {
            Ok(Some(sandbox)) if sandbox.state == SandboxState::Running => Ok(Some(sandbox)),
            // Still coming up, or already being woken by someone else. Waited for rather than
            // replaced: the sandbox keeps starting either way, so a second one beside it would
            // run with nobody holding its id. A slow data plane is answered with the failure.
            Ok(Some(sandbox)) if sandbox.state == SandboxState::Starting => {
                let generation = self.settle(CREATE, id).await?;
                Ok(Some(SandboxInstance {
                    sandbox_id: id.to_string(),
                    state: SandboxState::Running,
                    generation,
                }))
            }
            Ok(_) => Ok(None),
            Err(error) if error.code == "SANDBOX_UNREACHABLE" => Ok(None),
            Err(error) => Err(error.context(ErrorData::SandboxCommandFailed {
                failure: "getOrCreateFailed".to_string(),
                reason: format!("{GET_OR_CREATE}: reaching sandbox '{id}' failed"),
            })),
        }
    }

    /// The live sandboxes stamped with a caller key's display name, oldest first.
    async fn request_key_candidates(
        &self,
        requested_id: &str,
        operation: &str,
    ) -> Result<Vec<KeyedSandbox>> {
        // A sandbox made before the pause contract carries the plain name, a newer one the tagged
        // name; the key finds both.
        let display_name = request_key_display_name(requested_id);
        let tagged_name = tagged_display_name(&display_name);
        let listed = self
            .client
            .list_sandboxes_by_display_names(
                &self.engine,
                &[display_name.clone(), tagged_name.clone()],
            )
            .await
            .context(ErrorData::SandboxUnreachable {
                operation: operation.to_string(),
                reason: "the Agent Platform API did not answer a sandbox list".to_string(),
            })?;
        // The service matched on the display name; it is checked again here because the sandboxes
        // below are acted on (waited for, returned, a duplicate deleted for them).
        let mut candidates: Vec<_> = listed
            .into_iter()
            .filter(|sandbox| {
                sandbox
                    .display_name
                    .as_deref()
                    .is_some_and(|name| name == display_name || name == tagged_name)
                    && sandbox.state.as_deref().is_some_and(is_live_state)
            })
            .filter_map(|sandbox| {
                let id = sandbox
                    .name
                    .as_deref()
                    .and_then(sandbox_segment)?
                    .to_string();
                let created = sandbox
                    .create_time
                    .as_deref()
                    .and_then(|time| chrono::DateTime::parse_from_rfc3339(time).ok());
                Some(KeyedSandbox { id, created })
            })
            .collect();
        // A sandbox whose age is unknown sorts last: it never outranks one that is dated.
        candidates.sort_by(|a, b| {
            (a.created.is_none(), a.created, &a.id).cmp(&(b.created.is_none(), b.created, &b.id))
        });
        Ok(candidates)
    }

    /// The candidates for a key, once the oldest of them is out of its contention window.
    ///
    /// A sandbox younger than [`CONTENTION_WINDOW`] may still be superseded by an older one that is
    /// not listed yet, and would then be deleted by its own creator: handing it out now could give
    /// the caller a sandbox that is gone a moment later. So the rest of the window is waited out
    /// and the list is read again; whatever is oldest then is final.
    async fn settled_candidates(
        &self,
        requested_id: &str,
        operation: &str,
    ) -> Result<Vec<KeyedSandbox>> {
        let candidates = self.request_key_candidates(requested_id, operation).await?;
        let Some(age) = candidates.first().and_then(KeyedSandbox::age) else {
            return Ok(candidates);
        };
        let settled = CONTENTION_WINDOW + CLOCK_SKEW_ALLOWANCE;
        match settled.checked_sub(age) {
            Some(rest) if !rest.is_zero() => {
                tokio::time::sleep(rest.min(settled)).await;
                let candidates = self.request_key_candidates(requested_id, operation).await?;
                warn_on_duplicates(requested_id, &candidates);
                Ok(candidates)
            }
            _ => {
                warn_on_duplicates(requested_id, &candidates);
                Ok(candidates)
            }
        }
    }

    /// The list that decides a keyed create, tried again when it is not answered.
    async fn recheck_candidates(&self, key: &str) -> Result<Vec<KeyedSandbox>> {
        let mut attempt = 1;
        loop {
            match self.request_key_candidates(key, GET_OR_CREATE).await {
                Err(error) if attempt < RECHECK_ATTEMPTS => {
                    warn!(%error, attempt, "could not list the sandboxes for a key after a create");
                    attempt += 1;
                    tokio::time::sleep(RECHECK_BACKOFF).await;
                }
                Ok(candidates) => {
                    warn_on_duplicates(key, &candidates);
                    return Ok(candidates);
                }
                outcome => return outcome,
            }
        }
    }

    /// The first of `candidates` that can be reached, oldest first.
    ///
    /// `own` is a sandbox this call just made: it takes part in the ordering, so it can lose to an
    /// older one, and when nothing older is usable it is the answer (`None` here).
    async fn reach_first(
        &self,
        candidates: &[KeyedSandbox],
        own: Option<&str>,
    ) -> Result<Option<SandboxInstance>> {
        for candidate in candidates {
            if Some(candidate.id.as_str()) == own {
                return Ok(None);
            }
            if let Some(found) = self.reach_candidate(&candidate.id).await? {
                return Ok(Some(found));
            }
        }
        Ok(None)
    }

    /// A sandbox stamped with the caller's key, waited for rather than passed over.
    ///
    /// Unlike an id the caller handed in, a key's sandbox is usually one a concurrent caller made
    /// a moment ago: listed and running while its agent has not started answering. Replacing it
    /// would make the second sandbox this lookup exists to prevent, so it is settled like any
    /// other sandbox that is coming up. One that is terminated or gone is skipped; a paused one is
    /// returned as paused.
    async fn reach_candidate(&self, id: &str) -> Result<Option<SandboxInstance>> {
        let Some(sandbox) = self.read_sandbox(GET_OR_CREATE, id).await? else {
            return Ok(None);
        };
        match sandbox_state(GET_OR_CREATE, sandbox.state.as_deref())? {
            SandboxState::Running | SandboxState::Starting => {}
            // A paused sandbox is live and owns its key, as it does for `get`: it is handed out
            // as it is, not woken and not replaced by a second one beside it.
            SandboxState::Paused => {
                return Ok(Some(SandboxInstance {
                    sandbox_id: id.to_string(),
                    state: SandboxState::Paused,
                    generation: NO_GENERATION,
                }));
            }
            SandboxState::Terminated => return Ok(None),
        }
        match self.settle(CREATE, id).await {
            Ok(generation) => Ok(Some(SandboxInstance {
                sandbox_id: id.to_string(),
                state: SandboxState::Running,
                generation,
            })),
            // Taken down while it was waited for, most likely by the caller that lost a race.
            Err(error)
                if matches!(
                    &error.error,
                    Some(ErrorData::SandboxCommandFailed { failure, .. })
                        if failure == "sandboxGone" || failure == "sandboxTerminated"
                ) =>
            {
                Ok(None)
            }
            // A sandbox that holds the key but whose agent does not answer is not replaced by a
            // second one: it is reported by id, so the caller can terminate it (`get` of the key
            // returns the same id) or retry.
            Err(error) => Err(error.context(ErrorData::SandboxUnreachable {
                operation: GET_OR_CREATE.to_string(),
                reason: format!(
                    "sandbox '{id}' holds this key but is not answering; terminate it to free \
                     the key, or retry"
                ),
            })),
        }
    }

    /// A sandbox id that stays a single path segment.
    ///
    /// The id is interpolated into the proxy URL, so one carrying `/`, `..`, `?` or `#` would
    /// address a different sandbox — a resource the same engine grant can reach. The API mints
    /// these; this bounds the ones a caller hands back.
    fn checked_sandbox_id(operation: &str, sandbox_id: &str) -> Result<()> {
        if is_addressable_id(sandbox_id) {
            return Ok(());
        }
        Err(AlienError::new(ErrorData::InvalidInput {
            operation_context: operation.to_string(),
            details: format!(
                "sandbox id '{sandbox_id}' must be a single segment of letters, digits, '-' and \
                 '_', at most {MAX_SANDBOX_ID} characters"
            ),
            field_name: Some("sandboxId".to_string()),
        }))
    }

    /// Reads a sandbox, or `None` when it is gone, without judging it.
    async fn read_sandbox(
        &self,
        operation: &str,
        sandbox_id: &str,
    ) -> Result<Option<SandboxEnvironment>> {
        match self.client.get_sandbox(&self.engine, sandbox_id).await {
            Ok(sandbox) => Ok(Some(sandbox)),
            Err(error) if is_not_found(&error) => Ok(None),
            Err(error) => Err(error.context(ErrorData::SandboxUnreachable {
                operation: operation.to_string(),
                reason: "the Agent Platform API did not answer a sandbox read".to_string(),
            })),
        }
    }

    /// Polls a lifecycle operation to completion, returning its response payload.
    ///
    /// Bounded rather than open-ended: a caller waiting forever is its own outage, and the
    /// operation name is carried so an incomplete one can be resumed rather than lost.
    async fn await_operation(
        &self,
        operation: &str,
        started: Operation,
    ) -> Result<serde_json::Value> {
        let Some(name) = started.name.clone() else {
            return Err(AlienError::new(ErrorData::UnexpectedResponseFormat {
                provider: "gcp-agent-platform".to_string(),
                binding_name: operation.to_string(),
                field: "name".to_string(),
                response_json: "the operation carried no resource name to poll".to_string(),
            }));
        };

        let mut current = started;
        for _ in 0..OPERATION_POLL_ATTEMPTS {
            if current.done == Some(true) {
                return finish_operation(operation, &name, current);
            }
            tokio::time::sleep(OPERATION_POLL_INTERVAL).await;
            current =
                self.client
                    .get_operation(&name)
                    .await
                    .context(ErrorData::SandboxUnreachable {
                        operation: operation.to_string(),
                        reason: format!("could not read operation '{name}'"),
                    })?;
        }

        if current.done == Some(true) {
            return finish_operation(operation, &name, current);
        }
        Err(AlienError::new(ErrorData::SandboxUnreachable {
            operation: operation.to_string(),
            reason: format!("operation '{name}' did not complete within its polling budget"),
        }))
    }

    /// Sends one envelope through the `:execute` proxy and returns the agent's body verbatim.
    ///
    /// A client error is a transport failure — the proxy could not deliver or the API refused. A
    /// body the op's parser cannot read is the agent's own reason, handled by each verb. A
    /// not-found is reported as a gone sandbox so a caller does not read it as a live one.
    async fn execute_op(
        &self,
        sandbox_id: &str,
        operation: &str,
        envelope: serde_json::Value,
    ) -> Result<Vec<u8>> {
        let body = serde_json::to_vec(&envelope).map_err(|error| {
            AlienError::new(ErrorData::SerializationFailed {
                message: format!("could not encode the {operation} envelope: {error}"),
            })
        })?;

        self.client
            .execute(&self.engine, sandbox_id, &body)
            .await
            .map_err(|error| Self::execute_failed(operation, error))
    }

    fn execute_failed(
        operation: &str,
        error: AlienError<AgentPlatformErrorData>,
    ) -> AlienError<ErrorData> {
        if let Some(answer) = agent_answer(&error) {
            return error.context(ErrorData::SandboxCommandFailed {
                failure: "agentRefused".to_string(),
                reason: format!("{operation} was refused: {answer}"),
            });
        }
        if is_not_found(&error) {
            return error.context(ErrorData::SandboxCommandFailed {
                failure: "sandboxGone".to_string(),
                reason: format!("{operation}: the sandbox does not exist"),
            });
        }
        // The client does not tell a delivered-but-failed call apart from an undelivered one, so
        // a `:execute` carrying a command leaves its outcome unestablished. The cause stays on the
        // chain rather than in `reason`, keeping a redacted request body out of an externally
        // visible message.
        if is_reply_unreadable(&error) {
            return reply_too_large(operation, error);
        }
        if operation == RUN_COMMAND || operation == JOB_START {
            return error.context(ErrorData::SandboxOutcomeUnknown {
                operation: operation.to_string(),
                reason: "the sandbox did not complete the call".to_string(),
            });
        }
        error.context(ErrorData::SandboxCommandFailed {
            failure: "executeFailed".to_string(),
            reason: format!("{operation} could not be completed against the sandbox"),
        })
    }

    /// Confirms the agent answers and speaks the protocol, and returns the sandbox's generation.
    ///
    /// A sandbox can report `STATE_RUNNING` while every `:execute` fails, so a state read is not a
    /// health check; the agent has to answer for the sandbox to be usable. The reply carries the
    /// container boot id, from which the generation is derived so a caller can detect a container
    /// that was replaced under a stable sandbox name.
    async fn probe_agent(&self, operation: &str, sandbox_id: &str) -> Result<u64> {
        // Mapped to unreachable whatever the failure — a refused delivery, a probe that outran its
        // budget, an unparseable body, a protocol mismatch — because a health probe is idempotent
        // and the caller acts on the same thing each way: the agent cannot be reached, so
        // `get_or_create` provisions a fresh one rather than destroying a sandbox it did not create.
        let unreachable = |reason: String| {
            AlienError::new(ErrorData::SandboxUnreachable {
                operation: operation.to_string(),
                reason,
            })
        };

        let body = tokio::time::timeout(
            AGENT_PROBE_BUDGET,
            self.client.execute(
                &self.engine,
                sandbox_id,
                &serde_json::to_vec(&json!({ "v": AGENT_PROTOCOL_VERSION, "op": "health" }))
                    .unwrap_or_default(),
            ),
        )
        .await
        .map_err(|_| {
            unreachable(format!(
                "the sandbox's agent did not answer a health probe within {}s",
                AGENT_PROBE_BUDGET.as_secs()
            ))
        })?
        .map_err(|error| {
            // A caller with lifecycle access only (`sandbox/management`) is refused here with a
            // 403, which no retry changes. Name what is missing rather than say the agent is
            // unreachable, which reads as a transient fault.
            if is_permission_denied(&error) && (operation == PAUSE || operation == RESUME) {
                return error.context(ErrorData::SandboxCommandFailed {
                    failure: "executePermissionMissing".to_string(),
                    reason: format!(
                        "{operation}: on Google Cloud, pause and resume talk to the sandbox's agent \
                         to check that memory survived, so the caller needs sandbox/execute (or \
                         sandbox/remote-execute) as well as sandbox/management; the agent call was \
                         refused with 403"
                    ),
                });
            }
            error.context(ErrorData::SandboxUnreachable {
                operation: operation.to_string(),
                reason: "the sandbox's agent did not answer a health probe".to_string(),
            })
        })?;

        #[derive(Deserialize)]
        #[serde(rename_all = "camelCase")]
        struct Health {
            protocol_version: u32,
            boot_id: String,
        }

        let health: Health = serde_json::from_slice(&body).map_err(|_| {
            unreachable(format!(
                "the sandbox's agent answered a health probe with a body this provider cannot \
                 read: {}",
                truncated(&body)
            ))
        })?;

        if health.protocol_version != AGENT_PROTOCOL_VERSION {
            return Err(unreachable(format!(
                "the sandbox's agent speaks protocol {} where this provider speaks {}",
                health.protocol_version, AGENT_PROTOCOL_VERSION
            )));
        }
        // An agent that answers without a boot id cannot be told apart from a replaced container,
        // so the sandbox is refused rather than reconnected to a possibly-blank one.
        if health.boot_id.is_empty() {
            return Err(unreachable(
                "the sandbox's agent reported no container boot id, so its identity cannot be \
                 established"
                    .to_string(),
            ));
        }
        Ok(generation_from_boot_id(&health.boot_id))
    }

    /// Deletes a sandbox the caller will never receive, keeping the reason it is discarded.
    ///
    /// Every failure after the sandbox exists reaches here, so `create` has one delete rather than
    /// one beside each `?`. The delete's own failure names the leak without replacing the finding
    /// that caused it. A not-found delete is already success in the client.
    async fn discard(
        &self,
        sandbox_id: &str,
        reason: AlienError<ErrorData>,
    ) -> AlienError<ErrorData> {
        let Err(error) = self.client.delete_sandbox(&self.engine, sandbox_id).await else {
            return reason;
        };
        warn!(
            sandbox = %sandbox_id,
            %error,
            "could not delete a sandbox that was never handed to its caller"
        );
        reason.context(ErrorData::SandboxCommandFailed {
            failure: "sandboxLeftBehind".to_string(),
            reason: format!(
                "sandbox '{sandbox_id}' was not handed to its caller and could not be deleted, so \
                 it is still running"
            ),
        })
    }

    /// Waits for a created sandbox to reach `STATE_RUNNING`, confirms its agent answers, and returns
    /// the sandbox's generation.
    ///
    /// The running record is judged, not the create accept: a sandbox still coming up need not be
    /// addressable yet, and reading that as a failure would delete every one that answered early.
    async fn settle(&self, operation: &str, sandbox_id: &str) -> Result<u64> {
        for _ in 0..SANDBOX_READY_ATTEMPTS {
            let Some(sandbox) = self.read_sandbox(operation, sandbox_id).await? else {
                return Err(AlienError::new(ErrorData::SandboxCommandFailed {
                    failure: "sandboxGone".to_string(),
                    reason: format!("sandbox '{sandbox_id}' disappeared while it was coming up"),
                }));
            };
            match sandbox_state(operation, sandbox.state.as_deref())? {
                SandboxState::Running => {
                    return self.wait_until_servable(operation, sandbox_id).await
                }
                SandboxState::Terminated => {
                    return Err(AlienError::new(ErrorData::SandboxCommandFailed {
                        failure: "sandboxTerminated".to_string(),
                        reason: format!(
                            "sandbox '{sandbox_id}' reached a terminal state while starting"
                        ),
                    }));
                }
                // Waited on rather than woken: a fresh sandbox has no idle-suspend policy to pause
                // it before its first command — the binding carries no such field — so a suspended
                // reading here is a transient step on the way up, not a resting state to resume.
                SandboxState::Starting | SandboxState::Paused => {}
            }
            tokio::time::sleep(SANDBOX_READY_INTERVAL).await;
        }
        Err(AlienError::new(ErrorData::SandboxUnreachable {
            operation: operation.to_string(),
            reason: format!(
                "sandbox '{sandbox_id}' was not running after {}s",
                SANDBOX_READY_ATTEMPTS as u64 * SANDBOX_READY_INTERVAL.as_secs()
            ),
        }))
    }

    /// Probes a RUNNING sandbox's agent until it answers or [`AGENT_READY_TIMEOUT`] passes, returning
    /// the generation or the timeout over the last finished probe's cause. Every failure is retried,
    /// a 404 included: the proxy answers a not-yet-listening container with a relayed 404.
    async fn wait_until_servable(&self, operation: &str, sandbox_id: &str) -> Result<u64> {
        let deadline = tokio::time::Instant::now() + AGENT_READY_TIMEOUT;
        let mut last_error = None;
        loop {
            // Bounded by the deadline too, since one probe's own budget is as long as the wait.
            match tokio::time::timeout_at(deadline, self.probe_agent(operation, sandbox_id)).await {
                Ok(Ok(generation)) => return Ok(generation),
                // The probe reports anything a wait can cure as unreachable; a refusal it names
                // otherwise (the caller may not call the agent) is not cured by waiting.
                Ok(Err(error)) if error.code == "SANDBOX_COMMAND_FAILED" => return Err(error),
                Ok(Err(error)) => {
                    last_error = Some(error);
                    if tokio::time::Instant::now() + AGENT_READY_POLL >= deadline {
                        break;
                    }
                    tokio::time::sleep(AGENT_READY_POLL).await;
                }
                Err(_) => break,
            }
        }
        let timed_out = ErrorData::SandboxUnreachable {
            operation: operation.to_string(),
            reason: format!(
                "sandbox '{sandbox_id}' was running but its agent did not become servable within {}s",
                AGENT_READY_TIMEOUT.as_secs()
            ),
        };
        Err(match last_error {
            Some(error) => error.context(timed_out),
            None => AlienError::new(timed_out),
        })
    }

    /// Runs a short `/bin/sh` script inside the sandbox and returns what it printed. A script that
    /// exits non-zero, and every transport failure, is an error: the callers below must tell "the
    /// marker is absent" from "the marker could not be read".
    async fn marker_script(
        &self,
        operation: &str,
        sandbox_id: &str,
        script: String,
    ) -> Result<String> {
        let request = RunCommandRequest {
            command: "/bin/sh".to_string(),
            args: vec!["-c".to_string(), script],
            cwd: None,
            env: BTreeMap::new(),
            timeout: Duration::from_secs(20),
        };
        use futures::StreamExt;
        let mut frames = self.run_synchronous(sandbox_id, &request).await?;
        let mut stdout = Vec::new();
        let mut exit = None;
        while let Some(frame) = frames.next().await {
            match frame? {
                CommandOutput::Stdout { data, .. } => stdout.extend(data),
                CommandOutput::Exit { code, .. } => exit = Some(code),
                _ => {}
            }
        }
        if exit != Some(0) {
            return Err(AlienError::new(ErrorData::SandboxCommandFailed {
                failure: "pauseMarkerFailed".to_string(),
                reason: format!(
                    "{operation}: the pause marker script in sandbox '{sandbox_id}' did not \
                     succeed (exit {exit:?}); it needs /bin/sh in the image"
                ),
            }));
        }
        Ok(String::from_utf8_lossy(&stdout).trim().to_string())
    }

    /// [`Self::write_pause_marker`], tried up to three times: the agent that has just come up can
    /// refuse a call or two, and a marker that is not left reads as a replaced container later.
    async fn write_marker_with_retries(
        &self,
        operation: &str,
        sandbox_id: &str,
        generation: u64,
    ) -> Result<()> {
        let mut attempt = 1;
        loop {
            match self
                .write_pause_marker(operation, sandbox_id, generation)
                .await
            {
                Ok(()) => return Ok(()),
                Err(_) if attempt < 3 => {
                    attempt += 1;
                    tokio::time::sleep(LIFECYCLE_POLL_INTERVAL).await;
                }
                Err(error) => return Err(error),
            }
        }
    }

    /// Leaves `generation` in the sandbox for a later `resume`, replacing any earlier marker.
    async fn write_pause_marker(
        &self,
        operation: &str,
        sandbox_id: &str,
        generation: u64,
    ) -> Result<()> {
        let candidates = PAUSE_MARKER_DIRS
            .iter()
            .map(|dir| format!("{dir}/{PAUSE_MARKER_NAME}"))
            .collect::<Vec<_>>();
        let script = format!(
            "for f in {all}; do d=$(dirname \"$f\"); t=\"$f.tmp.$$\"; \
             if [ -d \"$d\" ] && [ -w \"$d\" ] && printf %s '{generation}' > \"$t\" && mv -f \"$t\" \"$f\"; then \
             for o in {all}; do [ \"$o\" = \"$f\" ] || rm -f \"$o\" 2>/dev/null; done; exit 0; fi; \
             rm -f \"$t\" 2>/dev/null; done; exit 1",
            all = candidates.join(" ")
        );
        self.marker_script(operation, sandbox_id, script)
            .await
            .map(|_| ())
    }

    /// The generation `pause` left, or `None` when no marker exists. A marker that cannot be read
    /// is an error, not an absent marker.
    async fn read_pause_marker(&self, sandbox_id: &str) -> Result<Option<u64>> {
        let candidates = PAUSE_MARKER_DIRS
            .iter()
            .map(|dir| format!("{dir}/{PAUSE_MARKER_NAME}"))
            .collect::<Vec<_>>();
        let script = format!(
            "for f in {all}; do if [ -e \"$f\" ]; then v=$(cat \"$f\" 2>/dev/null) || {{ echo unreadable; exit 0; }}; \
             echo \"gen:$v\"; exit 0; fi; done; echo none",
            all = candidates.join(" ")
        );
        // The agent that has just come back can refuse a call or two; reading is safe to repeat.
        let mut attempt = 1;
        let text = loop {
            match self.marker_script(RESUME, sandbox_id, script.clone()).await {
                Ok(text) => break text,
                Err(_) if attempt < 3 => {
                    attempt += 1;
                    tokio::time::sleep(LIFECYCLE_POLL_INTERVAL).await;
                }
                Err(error) => return Err(error),
            }
        };
        if text == "none" {
            return Ok(None);
        }
        // A marker that is there but cannot be read, or holds something else, is not an absent
        // marker: absence means the container was replaced.
        text.strip_prefix("gen:")
            .and_then(|value| value.trim().parse::<u64>().ok())
            .map(Some)
            .ok_or_else(|| {
                AlienError::new(ErrorData::SandboxCommandFailed {
                    failure: "pauseMarkerUnreadable".to_string(),
                    reason: format!(
                        "{RESUME}: the pause marker in sandbox '{sandbox_id}' exists but cannot \
                         be read ({}); the sandbox was not reported as kept or lost",
                        truncated(text.as_bytes())
                    ),
                })
            })
    }

    /// Runs a command inside the proxy's synchronous window, streaming the buffered NDJSON body.
    async fn run_synchronous(
        &self,
        sandbox_id: &str,
        request: &RunCommandRequest,
    ) -> Result<BoxStream<'static, Result<CommandOutput>>> {
        let envelope = exec_envelope("exec", sandbox_id, request);
        let body = self.execute_op(sandbox_id, RUN_COMMAND, envelope).await?;
        let frames = parse_exec_frames(&body)?;
        Ok(Box::pin(stream::iter(frames)))
    }

    /// Runs a command as a detached job whose output is polled for until it ends.
    async fn run_detached(
        &self,
        sandbox_id: &str,
        request: RunCommandRequest,
    ) -> Result<BoxStream<'static, Result<CommandOutput>>> {
        let timeout = request.timeout;
        let started = self.start_job(sandbox_id, request).await?;

        let state = JobPollState {
            client: self.client.clone(),
            engine: self.engine.clone(),
            sandbox_id: sandbox_id.to_string(),
            job_id: started.job_id,
            since_seq: None,
            pending: VecDeque::new(),
            finished: false,
            stopped: false,
            deadline_at: tokio::time::Instant::now() + timeout + JOB_POLL_GRACE,
            draining: false,
        };

        Ok(Box::pin(stream::unfold(state, job_poll_step)))
    }

    /// Refuses a command the agent would refuse anyway, before a call is spent on it.
    fn checked_command(operation: &str, request: &RunCommandRequest) -> Result<()> {
        if request.command.is_empty() {
            return Err(AlienError::new(ErrorData::InvalidInput {
                operation_context: operation.to_string(),
                details: "a command must name a program to run".to_string(),
                field_name: Some("command".to_string()),
            }));
        }
        // Refused rather than defaulted, and refused where it floors to zero milliseconds too: the
        // agent rejects a `timeoutMs` of 0, and a defaulted timeout is a hang waiting for a slow
        // day in a sandbox running code the caller does not control.
        if timeout_millis(request.timeout) == 0 {
            return Err(AlienError::new(ErrorData::SandboxCommandFailed {
                failure: "invalidRequest".to_string(),
                reason: "a command must carry a timeout of at least one millisecond".to_string(),
            }));
        }
        Ok(())
    }
}

/// The control-channel envelope that gives the agent its gateway replicas, once.
fn egress_proxy_envelope(replicas: &[String], ca: Option<&str>) -> serde_json::Value {
    let mut envelope = json!({
        "v": AGENT_PROTOCOL_VERSION,
        "op": "setEgressProxy",
        "replicas": replicas,
    });
    if let Some(ca) = ca {
        envelope["caCert"] = ca.into();
    }
    envelope
}

/// The trust variables a command runs with once the agent has installed the sandbox's bundle.
fn ca_environment(bundle_path: &str) -> Vec<(String, String)> {
    [
        "SSL_CERT_FILE",
        "REQUESTS_CA_BUNDLE",
        "CURL_CA_BUNDLE",
        "NODE_EXTRA_CA_CERTS",
    ]
    .into_iter()
    .map(|name| (name.to_string(), bundle_path.to_string()))
    .collect()
}

/// Message for host rules on a sandbox whose agent cannot install the CA.
const AGENT_WITHOUT_CA: &str =
    "this sandbox's agent predates trust-bundle delivery, so credential \
rules for an internet host cannot be served (HTTPS to the host could not be verified); rules for \
a link work. Create the sandbox again with an agent image from the current release";

/// The proxy variables a command runs with: the loopback forwarder, carrying the sandbox's own
/// identity token. The variables are reserved, so a caller cannot have set them.
fn proxy_environment(token: &str) -> Vec<(String, String)> {
    let proxy = format!("http://alien:{token}@{PROXY_LOOPBACK}");
    let mut env: Vec<(String, String)> = ["HTTPS_PROXY", "HTTP_PROXY", "https_proxy", "http_proxy"]
        .into_iter()
        .map(|name| (name.to_string(), proxy.clone()))
        .collect();
    env.extend(
        ["NO_PROXY", "no_proxy"]
            .into_iter()
            .map(|name| (name.to_string(), "localhost,127.0.0.1".to_string())),
    );
    env
}

impl Binding for GcpAgentPlatformSandbox {}

/// A runtime policy is validated like on every backend, then refused: Google Cloud has no
/// outbound allowlist. `Ok` when the caller asked for none.
fn refuse_runtime_policy(
    requested: Option<&alien_core::EgressPolicy>,
    declaration: Option<&SandboxEgress>,
) -> Result<()> {
    let Some(requested) = requested else {
        return Ok(());
    };
    super::egress::validate(requested, declaration)?;
    // `internet` equals what the sandbox already declares, so portable code may pass it.
    if *requested == alien_core::EgressPolicy::Internet {
        return Ok(());
    }
    Err(AlienError::new(
        ErrorData::SandboxEgressAllowlistUnsupported {
            reason: alien_core::GCP_NO_GATEWAY_POLICY.to_string(),
        },
    ))
}

#[async_trait]
impl Sandbox for GcpAgentPlatformSandbox {
    fn egress_declaration(&self) -> Option<&alien_core::SandboxEgress> {
        self.egress.as_ref()
    }
    fn as_any(&self) -> &dyn std::any::Any {
        self
    }

    /// Google's outbound path has no enforcement point of ours, so no policy can change.
    async fn update_egress(
        &self,
        sandbox_id: &str,
        egress: alien_core::EgressPolicy,
    ) -> Result<()> {
        // Through the gateway the policy is the sandbox's own record, changed live and applied
        // to its next connection. Without one (`none`) there is nothing to change.
        let Some(gateway) = &self.gateway else {
            return refuse_runtime_policy(Some(&egress), self.egress_declaration());
        };
        self.gateway_policy(Some(&egress))?;
        gateway.manager.update(sandbox_id, &egress).await
    }

    async fn update_credentials(
        &self,
        sandbox_id: &str,
        rules: Vec<alien_core::SandboxCredentialRule>,
    ) -> Result<()> {
        super::egress::validate_credentials(&rules)?;
        let gateway = self
            .gateway
            .as_ref()
            .ok_or_else(|| super::egress::unsupported("update_credentials"))?;
        // A host rule needs HTTPS interception, so the sandbox must trust the CA. A link rule
        // is plain HTTP inside the deployment and needs none.
        if rules.iter().any(|rule| rule.host.is_some())
            && self.agent_ca_path(sandbox_id).await?.is_none()
        {
            return Err(AlienError::new(ErrorData::OperationNotSupported {
                operation: "sandbox.updateCredentials".to_string(),
                reason: AGENT_WITHOUT_CA.to_string(),
            }));
        }
        gateway.manager.update_credentials(sandbox_id, &rules).await
    }

    /// The platform's row, unnarrowed. `sandboxLifetime` stays true even with no declared ttl:
    /// the API always sets `expireTime` on output, so an undeclared sandbox still carries a
    /// deadline the platform enforces.
    ///
    /// `interactiveCommands` is narrowed to what this binding can do: the stream goes through the
    /// sandbox's edge, so a binding without the signing identity (a manager-resolved one, or an
    /// install whose setup predates it) cannot run one and says so here instead of at the call.
    fn capabilities(&self) -> SandboxCapabilities {
        let mut capabilities = SandboxCapabilities::gcp_agent_platform();
        capabilities.interactive_commands = self.preview_signer.is_some();
        capabilities
    }

    async fn create(&self, request: CreateSandboxRequest) -> Result<SandboxInstance> {
        let policy = match &self.gateway {
            Some(_) => Some(self.gateway_policy(request.egress.as_ref())?),
            None => {
                refuse_runtime_policy(request.egress.as_ref(), self.egress_declaration())?;
                None
            }
        };
        // A sandbox takes no environment of its own: `SandboxCreateRequest` has no env field,
        // so silently dropping one would run the caller's code without the variables it asked for.
        // They travel per command through `run_command` instead.
        // `OperationNotSupported`, not `InvalidInput`: the value is fine, the backend has nowhere
        // to put it. AWS answers the identical condition the same way, and a portable caller
        // branching on the code must not get two answers for one situation.
        if !request.env.is_empty() {
            return Err(AlienError::new(ErrorData::OperationNotSupported {
                operation: CREATE.to_string(),
                reason: "Agent Platform sandboxes take no sandbox-level env; set env per command \
                         instead"
                    .to_string(),
            }));
        }

        // Same reason as `env` above: nowhere to carry a tenant key, so accepting one would
        // silently merge tenants into one sandbox.
        if request.tenant_key.is_some() {
            return Err(AlienError::new(ErrorData::OperationNotSupported {
                operation: CREATE.to_string(),
                reason: "Agent Platform sandboxes take no tenantKey; create one sandbox per \
                         tenant instead"
                    .to_string(),
            }));
        }

        let ttl = self
            .lifetime_seconds(request.timeout_ms, CREATE)?
            .map(|seconds| format!("{seconds}s"));

        let started = self
            .client
            .create_sandbox(
                &self.engine,
                SandboxCreateRequest {
                    // Set at create and never changeable after, so it carries the pause contract
                    // for the sandbox's whole life: `resume` reads it from Google, outside the
                    // container, to know that this sandbox keeps a marker.
                    display_name: Some(tagged_display_name(
                        &request
                            .sandbox_id
                            .as_deref()
                            .map(request_key_display_name)
                            .unwrap_or_else(|| UNKEYED_DISPLAY_NAME.to_string()),
                    )),
                    sandbox_environment_template: Some(self.template.clone()),
                    sandbox_environment_snapshot: None,
                    ttl,
                },
            )
            .await
            .context(ErrorData::SandboxUnreachable {
                operation: CREATE.to_string(),
                reason: "the Agent Platform API refused a sandbox create".to_string(),
            })?;

        let created: SandboxEnvironment = serde_json::from_value(
            self.await_operation(CREATE, started).await?,
        )
        .map_err(|error| {
            AlienError::new(ErrorData::UnexpectedResponseFormat {
                provider: "gcp-agent-platform".to_string(),
                binding_name: CREATE.to_string(),
                field: "response".to_string(),
                response_json: format!("the create operation resolved to a non-sandbox: {error}"),
            })
        })?;

        // The caller's requested id is not authoritative — the API allocates the name, and the
        // last segment is the id every later verb addresses it by. One this client cannot send is
        // one nothing can reach or reap, so an unreadable name is reported without a delete it
        // cannot target.
        let Some(sandbox_id) = created.name.as_deref().and_then(sandbox_segment) else {
            return Err(AlienError::new(ErrorData::UnexpectedResponseFormat {
                provider: "gcp-agent-platform".to_string(),
                binding_name: CREATE.to_string(),
                field: "name".to_string(),
                response_json: format!("{:?}", created.name),
            }));
        };
        let sandbox_id = sandbox_id.to_string();

        // Past here a sandbox exists the caller has no id for, so every failure deletes it.
        let ready = async {
            let generation = self.settle(CREATE, &sandbox_id).await?;
            if let Some(policy) = &policy {
                self.bring_up_gateway(&sandbox_id, policy).await?;
            }
            Ok(generation)
        }
        .await;
        match ready {
            Ok(generation) => {
                // The first marker, best effort: it lets a container that later replaces this
                // one be told from this one by the marker it lacks. A failed write never fails
                // the create (and never deletes the sandbox, which another caller may already
                // have found by its key): `pause` writes the marker again before pausing and
                // fails with a marker error if it cannot, and `resume` reports a lost memory only
                // when the marker script ran and found nothing.
                if let Err(error) = self
                    .write_marker_with_retries(CREATE, &sandbox_id, generation)
                    .await
                {
                    warn!(%sandbox_id, %error, "the first pause marker could not be written; pause will write it");
                }
                Ok(SandboxInstance {
                    sandbox_id,
                    state: SandboxState::Running,
                    generation,
                })
            }
            Err(error) => Err(self.discard(&sandbox_id, error).await),
        }
    }

    async fn get(&self, sandbox_id: &str) -> Result<Option<SandboxInstance>> {
        Self::checked_sandbox_id(GET, sandbox_id)?;
        if is_google_id(sandbox_id) {
            return self.get_by_id(sandbox_id).await;
        }
        // A caller's own key is not an id Google knows. It names the sandboxes `get_or_create`
        // stamped with it; the oldest live one answers.
        for candidate in self.settled_candidates(sandbox_id, GET).await? {
            let Some(sandbox) = self.read_sandbox(GET, &candidate.id).await? else {
                continue;
            };
            let state = sandbox_state(GET, sandbox.state.as_deref())?;
            // Stopped between the list and this read: it does not answer the key.
            if state == SandboxState::Terminated {
                continue;
            }
            // The key answers with the sandbox that holds it even when its agent does not, so a
            // caller that has only the key can still learn the id and terminate it. Such a
            // sandbox is reported with no generation, as any sandbox that is not usable is.
            let generation = if state == SandboxState::Running {
                match self.probe_agent(GET, &candidate.id).await {
                    Ok(generation) => generation,
                    Err(error) if error.code == "SANDBOX_UNREACHABLE" => {
                        warn!(sandbox_id = %candidate.id, %error, "the sandbox holding a key does not answer");
                        NO_GENERATION
                    }
                    Err(error) => return Err(error),
                }
            } else {
                NO_GENERATION
            };
            return Ok(Some(SandboxInstance {
                sandbox_id: candidate.id,
                state,
                generation,
            }));
        }
        Ok(None)
    }

    async fn get_or_create(&self, request: CreateSandboxRequest) -> Result<ResolvedSandbox> {
        if self.gateway.is_some() {
            self.gateway_policy(request.egress.as_ref())?;
        } else {
            refuse_runtime_policy(request.egress.as_ref(), self.egress_declaration())?;
        }
        let Some(key) = request.sandbox_id.clone() else {
            return self.create(request).await.map(ResolvedSandbox::created);
        };
        Self::checked_sandbox_id(GET_OR_CREATE, &key)?;

        if is_google_id(&key) {
            if let Some(found) = self.reach(&key).await? {
                return Ok(ResolvedSandbox::found(found));
            }
            // A number is read as the id Google minted, which is what a caller that saved the id
            // of a sandbox passes to get back to it or, when it is gone, to get a fresh one. That
            // is why an all-digit key cannot be told from an id and is not deduplicated: two
            // callers with the same number each create. Keys that mean to dedupe must contain a
            // letter, '-' or '_'.
            return self.create(request).await.map(ResolvedSandbox::created);
        }

        // Look before creating: Google names the sandbox itself, so a retry whose first answer
        // was lost, or a second process asking for the same key, would otherwise make a second.
        let candidates = self.settled_candidates(&key, GET_OR_CREATE).await?;
        if let Some(found) = self.reach_first(&candidates, None).await? {
            return Ok(ResolvedSandbox::found(found));
        }

        // A sandbox that lives shorter than the window cannot wait it out: it would end before the
        // call returns. Its wait is capped at half its lifetime, and what that gives up (an older
        // concurrent create the list shows late) is accepted for such short-lived sandboxes.
        let wait = match self.lifetime_seconds(request.timeout_ms, GET_OR_CREATE)? {
            Some(seconds) => CONTENTION_WINDOW.min(Duration::from_secs(u64::from(seconds)) / 2),
            None => CONTENTION_WINDOW,
        };
        let created = self.create(request).await?;
        let decide_at = tokio::time::Instant::now() + wait;
        let own = created.sandbox_id.clone();

        // Two callers can both have looked before either created. The oldest sandbox with the key
        // wins and every other caller deletes its own, so they converge on one.
        //
        // That is decided only once every older sandbox is listed (see [`CONTENTION_WINDOW`]),
        // which is counted from the moment the create returned, the latest anchor and so the safe one.
        // One decision per caller,
        // after the window: a caller that yielded to a sandbox on an earlier look could be handed
        // one that is deleted next.
        tokio::time::sleep_until(decide_at).await;
        let candidates = match self.recheck_candidates(&key).await {
            Ok(candidates) => candidates,
            // Not answered, so nothing says an older sandbox is absent, and `created` for a
            // possible duplicate would split the callers. The sandbox is kept: a caller that
            // looked meanwhile may have yielded to it, and a retry finds it by the key.
            //
            // `created` is false for nobody here: the call fails, and the sandbox is named in the
            // error's context (`sandboxId`). A retry resolves the key to the oldest sandbox and
            // answers `created: false` for it, so the caller that made it can see `false`.
            Err(error) => {
                let mut error = error.context(ErrorData::SandboxUnreachable {
                    operation: GET_OR_CREATE.to_string(),
                    reason: format!(
                        "sandbox '{own}' was created for this key but could not be checked \
                         against a concurrent create; retry, which finds it by the key"
                    ),
                });
                let mut context = match error.context.take() {
                    Some(serde_json::Value::Object(map)) => map,
                    _ => serde_json::Map::new(),
                };
                context.insert("sandboxId".to_string(), own.clone().into());
                error.context = Some(serde_json::Value::Object(context));
                return Err(error);
            }
        };
        let outcome = self.reach_first(&candidates, Some(&own)).await;
        if matches!(outcome, Ok(None)) {
            // The wait took time: the sandbox may have reached its lifetime meanwhile, and a
            // terminal one is gone, not created.
            return match self.read_sandbox(GET_OR_CREATE, &own).await? {
                Some(sandbox)
                    if sandbox_state(GET_OR_CREATE, sandbox.state.as_deref())?
                        != SandboxState::Terminated =>
                {
                    Ok(ResolvedSandbox::created(created))
                }
                _ => Err(AlienError::new(ErrorData::SandboxCommandFailed {
                    failure: "sandboxTerminated".to_string(),
                    reason: format!(
                        "sandbox '{own}' reached its lifetime while the call checked for a \
                         concurrent create; retry, or ask for a longer timeout"
                    ),
                })),
            };
        }
        // An older sandbox holds the key, whether or not it can be reached now: this one is the
        // duplicate either way and is deleted.
        if let Err(error) = self.terminate(&own).await {
            warn!(sandbox_id = %own, %error, "could not delete the losing duplicate create");
        }
        outcome.map(|winner| match winner {
            Some(winner) => ResolvedSandbox::found(winner),
            None => ResolvedSandbox::created(created),
        })
    }

    async fn list(&self) -> Result<Vec<SandboxInstance>> {
        let sandboxes = self.client.list_sandboxes(&self.engine).await.context(
            ErrorData::SandboxUnreachable {
                operation: "sandbox.list".to_string(),
                reason: "the Agent Platform API did not answer a sandbox list".to_string(),
            },
        )?;

        // A sandbox this provider cannot fully read — an unaddressable name or an unrecognised
        // state — is left out rather than surfaced as a handle to nothing or failing the whole
        // enumeration; one odd sandbox must not hide every other from an orphan sweep. Both halves
        // are skipped for the same reason, so leniency is consistent across the record.
        Ok(sandboxes
            .into_iter()
            .filter_map(|sandbox| {
                let sandbox_id = sandbox.name.as_deref().and_then(sandbox_segment)?;
                let state = sandbox_state("sandbox.list", sandbox.state.as_deref()).ok()?;
                // A bulk list does not probe each agent, so it reports no generation; a caller that
                // needs one reads the single sandbox through `get`.
                Some(SandboxInstance {
                    sandbox_id: sandbox_id.to_string(),
                    state,
                    generation: NO_GENERATION,
                })
            })
            .collect())
    }

    async fn run_command(
        &self,
        sandbox_id: &str,
        request: RunCommandRequest,
    ) -> Result<BoxStream<'static, Result<CommandOutput>>> {
        Self::checked_sandbox_id(RUN_COMMAND, sandbox_id)?;
        Self::checked_command(RUN_COMMAND, &request)?;
        let request = self.with_proxy_env(sandbox_id, request).await?;

        // The synchronous window is the proxy's, not the command's: a command that outlives one
        // `:execute` is detached as a job so a later poll can still reach its output.
        if request.timeout <= MAX_SYNCHRONOUS_TIMEOUT {
            self.run_synchronous(sandbox_id, &request).await
        } else {
            self.run_detached(sandbox_id, request).await
        }
    }

    /// Streams a command through the sandbox's edge to the agent's own `/v1/interactive`, the
    /// protocol every other backend's interactive commands use. `:execute` answers one request in
    /// about 30 seconds and cannot carry input, so it is not on this path.
    async fn run_interactive(
        &self,
        sandbox_id: &str,
        request: RunCommandRequest,
    ) -> Result<InteractiveCommand> {
        use super::agent_protocol::RUN_INTERACTIVE;
        Self::checked_sandbox_id(RUN_INTERACTIVE, sandbox_id)?;
        Self::checked_command(RUN_INTERACTIVE, &request)?;
        let Some(signer) = &self.preview_signer else {
            return Err(self.unsupported(
                RUN_INTERACTIVE,
                "this deployment has no edge signing identity, which interactive commands need \
                 to reach the agent; update the deployment's setup so it is created",
            ));
        };
        let request = self.with_proxy_env(sandbox_id, request).await?;

        let unreachable = |reason: &str| {
            AlienError::new(ErrorData::SandboxUnreachable {
                operation: RUN_INTERACTIVE.to_string(),
                reason: reason.to_string(),
            })
        };
        let agent = Arc::new(GcpEdgeAgent {
            http: self.edge_http.clone(),
            client: Arc::clone(&self.client),
            engine: self.engine.clone(),
            sandbox_id: sandbox_id.to_string(),
            private_endpoint: self.private_endpoint.clone(),
            signer: Arc::clone(signer),
            edge: tokio::sync::Mutex::new(None),
        });
        // A sandbox that does not exist is refused before the command starts; its edge host and
        // routing token are read with each credential.
        self.read_sandbox(RUN_INTERACTIVE, sandbox_id)
            .await?
            .ok_or_else(|| unreachable("the sandbox does not exist"))?;
        super::interactive::run_interactive(agent, request).await
    }

    async fn start_job(&self, sandbox_id: &str, request: RunCommandRequest) -> Result<JobStart> {
        Self::checked_sandbox_id(JOB_START, sandbox_id)?;
        Self::checked_command(JOB_START, &request)?;
        let request = self.with_proxy_env(sandbox_id, request).await?;

        let envelope = exec_envelope("jobStart", sandbox_id, &request);
        let body = self.execute_op(sandbox_id, JOB_START, envelope).await?;

        // The `:execute` succeeded, so the job was accepted and is running; only its id could not
        // be read. Nothing can poll or cancel it after this, and the command's own deadline is
        // what bounds it — so the outcome is unestablished rather than a reply that failed to read.
        let started: JobStartReply = serde_json::from_slice(&body).map_err(|_| {
            AlienError::new(ErrorData::UnexpectedResponseFormat {
                provider: "gcp-agent-platform".to_string(),
                binding_name: JOB_START.to_string(),
                field: "jobId".to_string(),
                response_json: truncated(&body),
            })
            .context(ErrorData::SandboxOutcomeUnknown {
                operation: JOB_START.to_string(),
                reason: "the job started and its id could not be read, so it cannot be polled"
                    .to_string(),
            })
        })?;

        Ok(JobStart {
            job_id: started.job_id,
        })
    }

    async fn poll_job(
        &self,
        sandbox_id: &str,
        job_id: &str,
        since_seq: Option<u64>,
    ) -> Result<JobPoll> {
        Self::checked_sandbox_id(JOB_POLL, sandbox_id)?;
        let reply = poll_once(
            self.client.as_ref(),
            &self.engine,
            sandbox_id,
            job_id,
            since_seq,
        )
        .await?;

        // The agent reports a finished job's outcome while pages of its output are still to be
        // read (`running` stays true until the last page). A caller that stops at the first
        // `exit` or `error` would miss those pages, so the outcome is public only when no pages
        // remain. `finished` stays internal: it is how this client avoids cancelling or timing
        // out a job that has already ended.
        let settled = !reply.running;
        Ok(JobPoll {
            running: reply.running,
            frames: reply
                .frames
                .into_iter()
                .map(WireFrame::into_output)
                .collect::<Result<Vec<_>>>()?,
            exit: reply.exit_code.filter(|_| settled).map(|code| JobExit {
                code,
                truncated: reply.truncated.unwrap_or(false),
            }),
            error: reply.error.filter(|_| settled).map(|error| JobError {
                code: error.code,
                message: error.message,
            }),
        })
    }

    async fn cancel_job(&self, sandbox_id: &str, job_id: &str) -> Result<()> {
        Self::checked_sandbox_id(JOB_CANCEL, sandbox_id)?;
        let body = self
            .client
            .execute(&self.engine, sandbox_id, &cancel_body(job_id))
            .await
            .map_err(|error| unanswered_job(JOB_CANCEL, error))?;

        if !cancel_confirmed(&body) {
            return Err(AlienError::new(ErrorData::SandboxCommandFailed {
                failure: "agentRefused".to_string(),
                reason: format!("{JOB_CANCEL}: {}", truncated(&body)),
            }));
        }

        Ok(())
    }

    async fn read_file(&self, sandbox_id: &str, path: &str) -> Result<Vec<u8>> {
        Self::checked_sandbox_id(READ_FILE, sandbox_id)?;

        #[derive(Deserialize)]
        #[serde(rename_all = "camelCase")]
        struct ReadFile {
            contents_base64: String,
            /// Absent from an agent that predates paging, which returns the whole file.
            total_bytes: Option<u64>,
            /// Identity of the file as the agent opened it (inode, modification time, size).
            /// Absent from an agent that predates it; the size then still has to agree.
            version: Option<String>,
        }

        // One `:execute` reply cannot carry a large file, so the file is read a page at a time
        // and joined here; the agent's own transfer limit is on the file, not on a page. Each
        // page reopens the file, so a page is only joined to the pages before it when the file is
        // the same one: a file replaced or changed between pages restarts the read from the
        // start once, and a second change fails rather than return a mix of two versions.
        let mut contents = Vec::new();
        let mut identity: Option<(Option<String>, u64)> = None;
        let mut restarted = false;
        loop {
            let body = self
                .execute_op(
                    sandbox_id,
                    READ_FILE,
                    json!({
                        "v": AGENT_PROTOCOL_VERSION,
                        "op": "readFile",
                        "path": path,
                        "offset": contents.len(),
                        "length": GCP_READ_PAGE_BYTES,
                    }),
                )
                .await?;
            let read: ReadFile = serde_json::from_slice(&body).map_err(|_| {
                AlienError::new(ErrorData::SandboxCommandFailed {
                    failure: "agentRefused".to_string(),
                    reason: format!("{READ_FILE} was refused: {}", truncated(&body)),
                })
            })?;
            let page = BASE64
                .decode(read.contents_base64.as_bytes())
                .map_err(|error| {
                    AlienError::new(ErrorData::UnexpectedResponseFormat {
                        provider: "gcp-agent-platform".to_string(),
                        binding_name: READ_FILE.to_string(),
                        field: "contentsBase64".to_string(),
                        response_json: format!(
                            "the agent returned data that is not base64: {error}"
                        ),
                    })
                })?;
            let Some(total) = read.total_bytes else {
                // An agent without paging ignored the range and sent the whole file.
                return Ok(page);
            };
            let seen = (read.version, total);
            match &identity {
                Some(first) if *first != seen => {
                    if restarted {
                        return Err(AlienError::new(ErrorData::SandboxFileChanged {
                            path: path.to_string(),
                        }));
                    }
                    restarted = true;
                    contents.clear();
                    identity = None;
                    // This page belongs to the new version only when it starts at the start; it
                    // was asked for at the old offset, so read again from 0.
                    continue;
                }
                Some(_) => {}
                None => identity = Some(seen),
            }
            let page_empty = page.is_empty();
            contents.extend_from_slice(&page);
            // An empty page ends the read even when the size says more: the file shrank, and
            // asking again for the same offset would never advance.
            if contents.len() as u64 >= total || page_empty {
                return Ok(contents);
            }
        }
    }

    async fn write_files(&self, sandbox_id: &str, files: BTreeMap<String, Vec<u8>>) -> Result<()> {
        Self::checked_sandbox_id("sandbox.writeFiles", sandbox_id)?;
        // One request per path, stopping at the first failure — the partial application every
        // backend performs, so a caller sees one contract rather than several. The agent's field
        // is `contentsBase64`; `contents` is dropped silently.
        for (path, contents) in files {
            let body = self
                .execute_op(
                    sandbox_id,
                    "sandbox.writeFiles",
                    json!({
                        "v": AGENT_PROTOCOL_VERSION,
                        "op": "writeFile",
                        "path": path,
                        "contentsBase64": BASE64.encode(&contents),
                    }),
                )
                .await?;
            confirm_empty_ok("sandbox.writeFiles", &body)?;
        }
        Ok(())
    }

    async fn preview(&self, sandbox_id: &str, port: u16) -> Result<PreviewCapability> {
        const PREVIEW: &str = "sandbox.preview";
        Self::checked_sandbox_id(PREVIEW, sandbox_id)?;
        // Neither ports nor signer: a manager-resolved binding, whose lease cannot sign the edge
        // credential. Say so rather than blame the port.
        if self.preview_ports.is_empty() && self.preview_signer.is_none() {
            return Err(self.unsupported(
                PREVIEW,
                "this binding carries no preview setup; a remote binding cannot preview on GCP \
                 because its lease cannot sign the edge credential. Use the binding the \
                 deployment itself provides",
            ));
        }
        // Port first, ownership second: an undeclared port is refused without spending a call.
        if !self.preview_ports.contains(&port) {
            return Err(self.unsupported(
                PREVIEW,
                &format!(
                    "port {port} is not one of this sandbox's declared preview ports {:?}",
                    self.preview_ports
                ),
            ));
        }
        let Some(signer) = &self.preview_signer else {
            return Err(self.unsupported(
                PREVIEW,
                "this deployment has no preview signing identity; re-run setup so it is created",
            ));
        };
        let unreachable = |reason: &str| {
            AlienError::new(ErrorData::SandboxUnreachable {
                operation: PREVIEW.to_string(),
                reason: reason.to_string(),
            })
        };

        let sandbox = self
            .read_sandbox(PREVIEW, sandbox_id)
            .await?
            .ok_or_else(|| unreachable("the sandbox does not exist"))?;
        let connection = sandbox.connection_info.as_ref();
        let host = connection
            .and_then(|info| info.load_balancer_hostname.clone())
            .ok_or_else(|| unreachable("the sandbox has no edge host yet"))?;
        let routing_token = connection
            .and_then(|info| info.routing_token.clone())
            .ok_or_else(|| unreachable("the sandbox has no routing token yet"))?;
        let deadline = sandbox
            .expire_time
            .as_deref()
            .and_then(|time| chrono::DateTime::parse_from_rfc3339(time).ok())
            .map(|time| time.timestamp());

        let now = chrono::Utc::now().timestamp();
        let key = (sandbox_id.to_string(), port);
        let cached = {
            let mut grants = self.grants.lock().expect("grant cache lock");
            // An expired entry is never read again, so it goes whenever the cache is touched.
            grants.retain(|_, grant| grant.expires_at > now);
            grants
                .get(&key)
                .filter(|grant| grant.expires_at - now > GRANT_REFRESH_MARGIN_SECONDS)
                .cloned()
        };
        let grant = match cached {
            Some(grant) => grant,
            None => {
                // The grant is requested over `:execute` with this caller's own credentials, so a
                // caller that may not run commands in the sandbox stops here: no edge credential
                // is signed and no header is returned. The same right opens the edge, which is why
                // preview on GCP is owner access.
                let body = self
                    .execute_op(
                        sandbox_id,
                        PREVIEW,
                        json!({
                            "v": AGENT_PROTOCOL_VERSION,
                            "op": "previewGrant",
                            "sandbox": sandbox_id,
                            "port": port,
                            "deadline": deadline,
                            "declaredPorts": self.preview_ports,
                        }),
                    )
                    .await
                    .context(ErrorData::SandboxCommandFailed {
                        failure: "previewNeedsExecute".to_string(),
                        reason: format!(
                            "{PREVIEW}: preview is gated by the right to run commands in this \
                             sandbox, and that call was not accepted. {}",
                            alien_core::GCP_PREVIEW_IS_COMMAND_ACCESS
                        ),
                    })?;
                let reply: PreviewGrantReply = serde_json::from_slice(&body).map_err(|_| {
                    AlienError::new(ErrorData::SandboxCommandFailed {
                        failure: "agentRefused".to_string(),
                        reason: "the agent's preview grant could not be read".to_string(),
                    })
                })?;
                let grant = CachedGrant {
                    capability: reply.capability,
                    expires_at: reply.expires_at,
                };
                self.grants
                    .lock()
                    .expect("grant cache lock")
                    .insert(key, grant.clone());
                tracing::info!(sandbox = sandbox_id, port, "preview granted");
                grant
            }
        };

        let edge = signer.sign().await?;
        let edge_jwt = edge.jwt;
        let agent_port = alien_core::sandbox_image::AGENT_PORT.to_string();
        let mut headers = BTreeMap::new();
        headers.insert("Authorization".to_string(), format!("Bearer {edge_jwt}"));
        headers.insert("X-Sandbox-Routing-Token".to_string(), routing_token.clone());
        headers.insert("X-Sandbox-Port".to_string(), agent_port.clone());
        headers.insert(
            alien_core::sandbox_image::PREVIEW_CAPABILITY_HEADER.to_string(),
            grant.capability,
        );
        headers.insert(
            alien_core::sandbox_image::PREVIEW_PORT_HEADER.to_string(),
            port.to_string(),
        );

        // Measured when the response is built, after the signing round trip, so time spent
        // getting here is not promised to the caller. Whichever of the grant and the edge
        // credential ends first is what the caller can rely on; the edge credential lives 300
        // seconds whatever the grant says, so callers refresh. The agent's clock decides when a
        // grant ends and this host's may read a few seconds behind it, so the grant is also
        // capped at the longest one the agent issues.
        let built = chrono::Utc::now().timestamp();
        let expires_in_seconds = (grant.expires_at - built)
            .min(edge.expires_at - built)
            .clamp(0, alien_core::sandbox_image::PREVIEW_CAPABILITY_MAX_SECONDS)
            as u64;

        Ok(PreviewCapability {
            endpoint: format!("https://{host}/v1/preview/{port}"),
            headers,
            allowed_ports: vec![port],
            expires_in_seconds,
            // The edge consumes `Authorization` for its own credential, so the caller's bearer
            // travels in this header and the agent re-emits it towards the daemon.
            caller_authorization_header: alien_core::sandbox_image::CALLER_AUTHORIZATION_HEADER
                .to_string(),
            // The edge reads its credentials from the subprotocol list on a WebSocket upgrade,
            // after the application's own protocols.
            subprotocols: vec!["v1.stream".to_string(), edge_jwt, routing_token, agent_port],
        })
    }

    /// Pauses the sandbox with its memory and running processes kept: `:pause`, then wait for
    /// `STATE_PAUSED`.
    ///
    /// Google offers no switch that stops a paused sandbox from waking: any request to it, a
    /// command or a preview call included, resumes it, so a paused sandbox stays paused only while
    /// nothing talks to it. A wake by a request is still checked: `resume` compares the container
    /// that answers with the marker `create` left and this call refreshes, so a container that
    /// replaced the sandbox is reported whoever woke it. The sandbox's generation is read first and
    /// kept, inside the sandbox, for that comparison.
    async fn pause(&self, sandbox_id: &str) -> Result<()> {
        Self::checked_sandbox_id(PAUSE, sandbox_id)?;
        // The call returns Ok only when a state read made after its last request to the sandbox
        // (the probe or `:pause`) shows `STATE_PAUSED`, and one more read after a short settle
        // still does. Another pause, or this call's own probe, can wake the sandbox at any point
        // before that; a sandbox found running at the end gets the whole pause again.
        const PAUSE_ATTEMPTS: usize = 3;
        let mut last_probe_error = None;
        for attempt in 1..=PAUSE_ATTEMPTS {
            let Some(sandbox) = self.read_sandbox(PAUSE, sandbox_id).await? else {
                return Err(AlienError::new(ErrorData::SandboxCommandFailed {
                    failure: "sandboxGone".to_string(),
                    reason: format!("{PAUSE}: sandbox '{sandbox_id}' does not exist"),
                }));
            };
            if !matches!(
                sandbox.state.as_deref(),
                Some("STATE_PAUSED" | "STATE_PAUSING")
            ) {
                if sandbox_state(PAUSE, sandbox.state.as_deref())? != SandboxState::Running {
                    return Err(AlienError::new(ErrorData::SandboxCommandFailed {
                        failure: "sandboxNotRunning".to_string(),
                        reason: format!(
                            "{PAUSE}: sandbox '{sandbox_id}' is not running, so there is nothing \
                             to pause"
                        ),
                    }));
                }
                // Read and written before the call: after a pause the agent is not reachable to
                // ask. The marker lives in the sandbox, so whichever process resumes it can
                // compare.
                match self.probe_agent(PAUSE, sandbox_id).await {
                    Ok(generation) => {
                        // The marker write and the pause request can also wake or race a sandbox
                        // another pause just paused, so their failures go the same way as a
                        // failed probe.
                        let step = async {
                            self.write_pause_marker(PAUSE, sandbox_id, generation)
                                .await?;
                            self.request_pause(sandbox_id).await
                        }
                        .await;
                        last_probe_error = step.err();
                    }
                    // A failed probe may be the wake of a sandbox another pause just paused. The
                    // end check below decides; it is not a result on its own.
                    Err(error) => last_probe_error = Some(error),
                }
            }
            if self.paused_and_holding(sandbox_id).await? {
                return Ok(());
            }
            if attempt < PAUSE_ATTEMPTS {
                tokio::time::sleep(LIFECYCLE_POLL_INTERVAL).await;
            }
        }
        if let Some(error) = last_probe_error {
            return Err(error);
        }
        Err(AlienError::new(ErrorData::SandboxCommandFailed {
            failure: "pauseDidNotHold".to_string(),
            reason: format!(
                "{PAUSE}: pause did not hold: something keeps waking sandbox '{sandbox_id}'"
            ),
        }))
    }

    /// Wakes a paused sandbox: `:resume`, then wait for `STATE_RUNNING` and for the agent to answer.
    ///
    /// Fails, without a retry being worth making, when the container that answers is not the one
    /// `pause` left its generation in. Google has reported a resumed sandbox with a new container
    /// before, and what the sandbox held is gone then; handing that back as a kept sandbox would
    /// lose state silently.
    async fn resume(&self, sandbox_id: &str) -> Result<()> {
        Self::checked_sandbox_id(RESUME, sandbox_id)?;

        let mut attempt = 0;
        // Whether the sandbox was up when the call began. Nothing paused it then, so a missing
        // marker is not a sign of lost memory.
        let mut running_on_entry = None;
        let mut carries_marker: Option<bool> = None;
        loop {
            let Some(sandbox) = self.read_sandbox(RESUME, sandbox_id).await? else {
                return Err(AlienError::new(ErrorData::SandboxCommandFailed {
                    failure: "sandboxGone".to_string(),
                    reason: format!("{RESUME}: sandbox '{sandbox_id}' does not exist"),
                }));
            };
            running_on_entry.get_or_insert(sandbox.state.as_deref() == Some("STATE_RUNNING"));
            carries_marker.get_or_insert(
                sandbox
                    .display_name
                    .as_deref()
                    .is_some_and(is_tagged_display_name),
            );
            match sandbox.state.as_deref() {
                // Already up, or being woken by a request that reached it first.
                Some("STATE_RUNNING" | "STATE_RESUMING") => break,
                // `:resume` is refused with a 400 while the pause is still under way.
                Some("STATE_PAUSING") => {}
                other => {
                    if sandbox_state(RESUME, other)? == SandboxState::Terminated {
                        return Err(AlienError::new(ErrorData::SandboxCommandFailed {
                            failure: "sandboxTerminated".to_string(),
                            reason: format!(
                                "{RESUME}: sandbox '{sandbox_id}' has ended and cannot be resumed"
                            ),
                        }));
                    }
                    match self.client.resume_sandbox(&self.engine, sandbox_id).await {
                        Ok(started) => {
                            self.await_operation(RESUME, started).await?;
                            break;
                        }
                        // A request reached the paused sandbox first and its wake is under way.
                        Err(error) if is_wake_in_progress(&error) => break,
                        Err(error) if http_status(&error) == Some(400) => {}
                        Err(error) => {
                            return Err(error.context(ErrorData::SandboxCommandFailed {
                                failure: "resumeFailed".to_string(),
                                reason: format!(
                                    "{RESUME}: sandbox '{sandbox_id}' could not be resumed"
                                ),
                            }))
                        }
                    }
                }
            }
            attempt += 1;
            if attempt >= LIFECYCLE_POLL_ATTEMPTS {
                return Err(AlienError::new(ErrorData::SandboxUnreachable {
                    operation: RESUME.to_string(),
                    reason: format!(
                        "sandbox '{sandbox_id}' was still pausing after {}s, so it could not be \
                         resumed",
                        LIFECYCLE_POLL_ATTEMPTS as u64 * LIFECYCLE_POLL_INTERVAL.as_secs()
                    ),
                }));
            }
            tokio::time::sleep(LIFECYCLE_POLL_INTERVAL).await;
        }

        self.wait_for_state(RESUME, sandbox_id, "STATE_RUNNING")
            .await?;
        let generation = self.settle(RESUME, sandbox_id).await?;

        // The container that answers must be the one that was paused. Its generation is compared
        // with the one `pause` left inside the sandbox; a replaced container has no such file.
        let memory_lost = |reason: &str| {
            AlienError::new(ErrorData::SandboxMemoryLost {
                sandbox_id: sandbox_id.to_string(),
                reason: reason.to_string(),
            })
        };
        match self.read_pause_marker(sandbox_id).await? {
            // Left in place: a second caller resuming the same sandbox reads it too, and a later
            // container that replaced this one has no such file, so a stale marker cannot be
            // mistaken for a new pause. The next `pause` overwrites it.
            Some(paused_as) if paused_as == generation => Ok(()),
            Some(_) => Err(memory_lost(
                "the container that answers is not the one that was paused; it runs a container \
                 that holds only what its image provides",
            )),
            // A sandbox made with the pause contract always holds a marker, from create on, so a
            // missing one is a container that replaced it, whether it was paused or not and
            // whatever woke it.
            None if carries_marker == Some(true) => Err(memory_lost(
                "the container that answers has no pause marker, so it is not the one this \
                 sandbox started with; it runs a container that holds only what its image \
                 provides",
            )),
            // A sandbox made before the contract: up when the call began and never paused by
            // this binding, there is no memory to lose, and a resume before every use stays a
            // no-op, as on the other backends.
            None if running_on_entry == Some(true) => Ok(()),
            None => Err(memory_lost(
                "it restarted while it was paused, or was not paused by this binding, so its \
                 memory cannot be confirmed kept; it runs a container that holds only what its \
                 image provides",
            )),
        }
    }

    async fn snapshot(&self, sandbox_id: &str) -> Result<String> {
        Self::checked_sandbox_id("sandbox.snapshot", sandbox_id)?;
        // A generated display name, because the API takes one and the caller does not supply it.
        // The trait has no restore verb, so the returned name is not yet consumable through it —
        // restore is `create` from a snapshot, which this backend can do but the trait cannot ask.
        let display_name = format!("snap-{}", uuid::Uuid::new_v4().simple());
        let started = self
            .client
            .snapshot(&self.engine, sandbox_id, &display_name)
            .await
            .context(ErrorData::SandboxCommandFailed {
                failure: "snapshotFailed".to_string(),
                reason: format!("sandbox.snapshot: sandbox '{sandbox_id}' could not be captured"),
            })?;

        let snapshot: SandboxSnapshot =
            serde_json::from_value(self.await_operation("sandbox.snapshot", started).await?)
                .map_err(|error| {
                    AlienError::new(ErrorData::UnexpectedResponseFormat {
                        provider: "gcp-agent-platform".to_string(),
                        binding_name: "sandbox.snapshot".to_string(),
                        field: "response".to_string(),
                        response_json: format!(
                            "the snapshot operation resolved to a non-snapshot: {error}"
                        ),
                    })
                })?;

        snapshot.name.ok_or_else(|| {
            AlienError::new(ErrorData::UnexpectedResponseFormat {
                provider: "gcp-agent-platform".to_string(),
                binding_name: "sandbox.snapshot".to_string(),
                field: "name".to_string(),
                response_json: "the snapshot completed without a resource name".to_string(),
            })
        })
    }

    async fn terminate(&self, sandbox_id: &str) -> Result<()> {
        // The record goes first, so the sandbox's identity can open no new connection even if the
        // delete is slow. A failure to remove it is reported, not swallowed: the record outlives
        // the sandbox until its token expires.
        if let Some(gateway) = &self.gateway {
            gateway.manager.delete(sandbox_id).await?;
            self.proxy_tokens
                .lock()
                .expect("proxy token cache lock")
                .remove(sandbox_id);
        }
        let outcome = self.delete_until_gone(sandbox_id).await;
        if outcome.is_ok() {
            // Nothing can use a grant for a sandbox that is gone, and a long-lived binding that
            // creates sandboxes continually would otherwise hold every one it ever granted.
            self.forget_grants(sandbox_id);
        }
        outcome
    }
}

/// One step of a detached job's poll loop, yielding output frames as they arrive and a terminal
/// item once the job ends.
async fn job_poll_step(mut state: JobPollState) -> Option<(Result<CommandOutput>, JobPollState)> {
    loop {
        if let Some(item) = state.pending.pop_front() {
            return Some((item, state));
        }
        if state.finished {
            return None;
        }

        if !state.draining && tokio::time::Instant::now() >= state.deadline_at {
            // The deadline is this client's decision, so it only names an outcome once the cancel
            // that makes it true has landed. A cancel that fails leaves the job running, and the
            // caller has to be told that rather than that the command was stopped.
            let cancelled = state
                .client
                .execute(
                    &state.engine,
                    &state.sandbox_id,
                    &cancel_body(&state.job_id),
                )
                .await;
            let confirmed = cancelled.as_ref().is_ok_and(|body| cancel_confirmed(body));
            state.pending.push_back(Err(match cancelled {
                Ok(_) if confirmed => AlienError::new(ErrorData::SandboxCommandFailed {
                    failure: "timeoutExceeded".to_string(),
                    reason: "the command's deadline elapsed before its job reported an outcome"
                        .to_string(),
                }),
                Ok(_) => AlienError::new(ErrorData::SandboxOutcomeUnknown {
                    operation: RUN_COMMAND.to_string(),
                    reason: "the command's deadline elapsed and its job did not confirm the cancel"
                        .to_string(),
                }),
                Err(error) => error.context(ErrorData::SandboxOutcomeUnknown {
                    operation: RUN_COMMAND.to_string(),
                    reason: "the command's deadline elapsed and its job could not be cancelled"
                        .to_string(),
                }),
            }));
            state.finished = true;
            // Only a landed cancel stops the job; the other two arms report an outcome nobody
            // established, so the drop is left armed to try again.
            state.stopped = confirmed;
            continue;
        }

        let poll = match poll_once(
            state.client.as_ref(),
            &state.engine,
            &state.sandbox_id,
            &state.job_id,
            state.since_seq,
        )
        .await
        {
            Ok(poll) => poll,
            // A standalone poll is repeatable, but this one watches a running command, and giving
            // up on it leaves that command's outcome unestablished.
            Err(error) => {
                // A reply the proxy refused for size says what happened and will again; the job
                // is still stopped by this stream's drop, so it is not an unknown outcome.
                state.pending.push_back(Err(if is_reply_unreadable(&error) {
                    error
                } else {
                    error.context(ErrorData::SandboxOutcomeUnknown {
                        operation: RUN_COMMAND.to_string(),
                        reason: "the job is no longer watched".to_string(),
                    })
                }));
                state.finished = true;
                continue;
            }
        };

        // The agent holds a job's outcome back until every buffered frame has been returned, one
        // budgeted reply at a time. A poll that returned frames is that drain, so it earns the
        // grace again: the drain is bounded by what the agent buffered, and a command that ran
        // its whole timeout must not be reported as timed out for output still on its way.
        if poll.finished {
            state.draining = true;
        }
        if !poll.frames.is_empty() {
            state.deadline_at = state
                .deadline_at
                .max(tokio::time::Instant::now() + JOB_POLL_GRACE);
        }

        for frame in poll.frames {
            // A seq gap is truncated output, not a frame still to come, so the cursor takes the
            // highest seq seen and the loop never waits for a "missing" one; `max` rather than the
            // last frame's seq so an out-of-order frame cannot walk the cursor backwards.
            state.since_seq = state.since_seq.max(frame.seq());
            let output = frame.into_output();
            // As in the synchronous path: a frame that will not convert ends the poll rather than
            // being queued ahead of a terminal result that would contradict it.
            let failed = output.is_err();
            state.pending.push_back(output);
            if failed {
                state.finished = true;
                break;
            }
        }

        if !poll.running {
            // The terminal outcome is the envelope's, not a frame's: a clean exit carries a code,
            // and a deadline, spawn failure or cancel carries an error object with no code.
            let terminal = match poll.error {
                Some(error) => Err(AlienError::new(ErrorData::SandboxCommandFailed {
                    failure: error.code,
                    reason: error.message,
                })),
                // A job that finished without an exit code never established its outcome; an
                // invented code is indistinguishable from one the command really exited with.
                None => match poll.exit_code {
                    Some(code) => Ok(CommandOutput::Exit {
                        code,
                        truncated: poll.truncated.unwrap_or(false),
                    }),
                    None => Err(AlienError::new(ErrorData::SandboxOutcomeUnknown {
                        operation: RUN_COMMAND.to_string(),
                        reason: "the job finished without reporting an exit code".to_string(),
                    })),
                },
            };
            state.pending.push_back(terminal);
            state.finished = true;
            state.stopped = true;
            continue;
        }

        if state.pending.is_empty() {
            tokio::time::sleep(JOB_POLL_INTERVAL).await;
        }
    }
}

/// One `jobPoll` against a sandbox, classified as a standalone poll: nothing about the job
/// changes, so a call that fails is worth repeating. `run_command`'s loop re-contexts it.
async fn poll_once(
    client: &dyn AgentPlatformApi,
    engine: &str,
    sandbox_id: &str,
    job_id: &str,
    since_seq: Option<u64>,
) -> Result<JobPollReply> {
    let body = client
        .execute(engine, sandbox_id, &poll_body(job_id, since_seq))
        .await
        .map_err(|error| unanswered_job(JOB_POLL, error))?;

    serde_json::from_slice(&body).map_err(|_| {
        AlienError::new(ErrorData::UnexpectedResponseFormat {
            provider: "gcp-agent-platform".to_string(),
            binding_name: JOB_POLL.to_string(),
            field: "jobPoll".to_string(),
            response_json: truncated(&body),
        })
    })
}

/// A poll or cancel that did not complete. Both leave the job exactly as it was, so unlike a
/// command they carry the retry signal; a sandbox that is gone is an answer rather than a failure.
fn unanswered_job(
    operation: &str,
    error: AlienError<AgentPlatformErrorData>,
) -> AlienError<ErrorData> {
    if is_not_found(&error) {
        return error.context(ErrorData::SandboxCommandFailed {
            failure: "sandboxGone".to_string(),
            reason: format!("{operation}: the sandbox does not exist"),
        });
    }
    if is_reply_unreadable(&error) {
        return reply_too_large(operation, error);
    }
    error.context(ErrorData::SandboxUnreachable {
        operation: operation.to_string(),
        reason: "the sandbox did not complete the call".to_string(),
    })
}

/// Whether a `jobCancel` reply is the cancel landing.
///
/// A reply arriving is not the cancel succeeding: a cancelled job answers with the empty object and
/// a refusal — `JobNotFound`, say — with the agent's error text, both through a successful
/// `:execute`. A success body that grew a field then reads as unknown, never a refusal as landed.
fn cancel_confirmed(body: &[u8]) -> bool {
    serde_json::from_slice::<serde_json::Value>(body)
        .is_ok_and(|value| value.as_object().is_some_and(serde_json::Map::is_empty))
}

/// The id a started job answers to, as the agent's `jobStart` returns it.
#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct JobStartReply {
    job_id: String,
}

/// The bookkeeping a detached job's poll loop carries between steps.
struct JobPollState {
    client: Arc<dyn AgentPlatformApi>,
    engine: String,
    sandbox_id: String,
    job_id: String,
    since_seq: Option<u64>,
    pending: VecDeque<Result<CommandOutput>>,
    finished: bool,
    /// Set only where the job itself ended, so a stream that ends any other way still cancels.
    stopped: bool,
    deadline_at: tokio::time::Instant,
    /// The agent reported the command ended and is paging out the rest of its output. The
    /// deadline bounds a command, not the reading of one that is over, so it no longer applies.
    draining: bool,
}

/// Kills the command a dropped stream stops reading.
///
/// Where a command's frames ride a transport the caller can close, that close is the kill. A
/// detached job has no such transport, so the cancel is sent here or the job runs to its full
/// timeout, billing, with nobody able to reach it.
impl Drop for JobPollState {
    fn drop(&mut self) {
        if self.stopped {
            return;
        }
        let Ok(runtime) = tokio::runtime::Handle::try_current() else {
            warn!(
                sandbox = %self.sandbox_id,
                job = %self.job_id,
                "a job's stream was dropped outside a runtime, so the job runs to its timeout"
            );
            return;
        };

        let client = self.client.clone();
        let engine = self.engine.clone();
        let sandbox_id = self.sandbox_id.clone();
        let job_id = self.job_id.clone();
        runtime.spawn(async move {
            // The reader is gone, so a failure has nobody to be returned to; what it leaves
            // running is named instead.
            match tokio::time::timeout(
                AGENT_PROBE_BUDGET,
                client.execute(&engine, &sandbox_id, &cancel_body(&job_id)),
            )
            .await
            {
                Ok(Ok(body)) if cancel_confirmed(&body) => {}
                Ok(Ok(body)) => warn!(
                    sandbox = %sandbox_id,
                    job = %job_id,
                    reply = %truncated(&body),
                    "a dropped job's cancel was refused, so the job runs to its timeout"
                ),
                Ok(Err(error)) => warn!(
                    sandbox = %sandbox_id,
                    job = %job_id,
                    %error,
                    "a dropped job's cancel did not land, so the job may run to its timeout"
                ),
                Err(_) => warn!(
                    sandbox = %sandbox_id,
                    job = %job_id,
                    budget_secs = AGENT_PROBE_BUDGET.as_secs(),
                    "a dropped job's cancel went unanswered, so the job may run to its timeout"
                ),
            }
        });
    }
}

/// A job's output so far, and how it ended once it has. Mirrors the agent's `jobPoll` reply.
#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct JobPollReply {
    running: bool,
    /// The command has ended and only buffered output is left to read. Absent from agents that
    /// predate it, which read as not finished.
    #[serde(default)]
    finished: bool,
    #[serde(default)]
    frames: Vec<WireFrame>,
    #[serde(default)]
    exit_code: Option<i32>,
    #[serde(default)]
    truncated: Option<bool>,
    #[serde(default)]
    error: Option<JobErrorReply>,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct JobErrorReply {
    code: String,
    message: String,
}

/// A frame as the agent writes it, shared by the synchronous NDJSON body and the job frames.
#[derive(Deserialize)]
#[serde(rename_all = "camelCase", tag = "t")]
enum WireFrame {
    Stdout {
        seq: u64,
        data: String,
    },
    Stderr {
        seq: u64,
        data: String,
    },
    Exit {
        code: i32,
        #[serde(default)]
        truncated: bool,
    },
    Error {
        code: String,
        message: String,
    },
}

impl WireFrame {
    fn is_terminal(&self) -> bool {
        matches!(self, Self::Exit { .. } | Self::Error { .. })
    }

    fn seq(&self) -> Option<u64> {
        match self {
            Self::Stdout { seq, .. } | Self::Stderr { seq, .. } => Some(*seq),
            _ => None,
        }
    }

    fn into_output(self) -> Result<CommandOutput> {
        match self {
            Self::Stdout { seq, data } => Ok(CommandOutput::Stdout {
                seq,
                data: decode_frame_data(&data)?,
            }),
            Self::Stderr { seq, data } => Ok(CommandOutput::Stderr {
                seq,
                data: decode_frame_data(&data)?,
            }),
            Self::Exit { code, truncated } => Ok(CommandOutput::Exit { code, truncated }),
            // An error frame is the command's outcome, so it surfaces as an error rather than a
            // stream that simply stopped.
            Self::Error { code, message } => {
                Err(AlienError::new(ErrorData::SandboxCommandFailed {
                    failure: code,
                    reason: message,
                }))
            }
        }
    }
}

/// A frame that arrived is proof the command ran, so a payload that will not decode leaves the
/// outcome unestablished rather than merely malformed.
fn decode_frame_data(data: &str) -> Result<Vec<u8>> {
    BASE64.decode(data).map_err(|error| {
        AlienError::new(ErrorData::UnexpectedResponseFormat {
            provider: "gcp-agent-platform".to_string(),
            binding_name: RUN_COMMAND.to_string(),
            field: "data".to_string(),
            response_json: format!("an output frame's data is not base64: {error}"),
        })
        .context(ErrorData::SandboxOutcomeUnknown {
            operation: RUN_COMMAND.to_string(),
            reason: "an output frame did not decode".to_string(),
        })
    })
}

/// Turns the agent's buffered NDJSON body into output frames.
///
/// A body that is not frames at all is the agent's error, reported as a refusal. A body that ends
/// without a terminal frame is a transport failure, not a command that finished: the command had
/// started, so the trailing item says the outcome is unknown rather than letting a truncated
/// stream read as success.
fn parse_exec_frames(body: &[u8]) -> Result<Vec<Result<CommandOutput>>> {
    let mut frames = Vec::new();
    let mut saw_any = false;
    let mut saw_terminal = false;

    for line in body.split(|byte| *byte == b'\n') {
        if line.is_empty() {
            continue;
        }
        match serde_json::from_slice::<WireFrame>(line) {
            Ok(frame) => {
                saw_any = true;
                saw_terminal |= frame.is_terminal();
                let output = frame.into_output();
                // A frame that will not convert ends the body: letting a later exit follow would
                // answer the question this item just reported as unanswerable. `saw_terminal`
                // stops the trailing item below from saying the same thing twice.
                let failed = output.is_err();
                frames.push(output);
                if failed {
                    saw_terminal = true;
                    break;
                }
            }
            Err(error) => {
                if !saw_any {
                    return Err(AlienError::new(ErrorData::SandboxCommandFailed {
                        failure: "agentRefused".to_string(),
                        reason: format!("run_command was refused: {}", truncated(body)),
                    }));
                }
                // Frames already arrived, so the command ran and this leaves its end unknown.
                // `saw_terminal` stops the trailing item below from saying the same thing twice.
                frames.push(Err(AlienError::new(ErrorData::UnexpectedResponseFormat {
                    provider: "gcp-agent-platform".to_string(),
                    binding_name: RUN_COMMAND.to_string(),
                    field: "frame".to_string(),
                    response_json: format!("an output frame did not parse: {error}"),
                })
                .context(ErrorData::SandboxOutcomeUnknown {
                    operation: RUN_COMMAND.to_string(),
                    reason: "an output frame did not parse".to_string(),
                })));
                saw_terminal = true;
                break;
            }
        }
    }

    if !saw_any {
        return Err(AlienError::new(ErrorData::SandboxCommandFailed {
            failure: "agentRefused".to_string(),
            reason: "run_command returned an empty body".to_string(),
        }));
    }
    if !saw_terminal {
        frames.push(Err(AlienError::new(ErrorData::SandboxOutcomeUnknown {
            operation: RUN_COMMAND.to_string(),
            reason: "the command's output ended without a terminal frame".to_string(),
        })));
    }
    Ok(frames)
}

/// The envelope for `exec` or `jobStart`. `timeoutMs` is the field the agent reads; both ops take
/// the identical body.
fn exec_envelope(op: &str, _sandbox_id: &str, request: &RunCommandRequest) -> serde_json::Value {
    json!({
        "v": AGENT_PROTOCOL_VERSION,
        "op": op,
        "command": request.argv(),
        "timeoutMs": timeout_millis(request.timeout),
        "cwd": request.cwd,
        "env": request.env,
        // Only the synchronous call is cut at the budget. A job keeps its whole output, and each
        // poll is bounded instead (see `poll_body`), so a job can return what `exec` cannot.
        "replyBudget": (op == "exec").then_some(GCP_STREAM_REPLY_BUDGET),
    })
}

fn poll_body(job_id: &str, since_seq: Option<u64>) -> Vec<u8> {
    serde_json::to_vec(&json!({
        "v": AGENT_PROTOCOL_VERSION,
        "op": "jobPoll",
        "jobId": job_id,
        "sinceSeq": since_seq,
        // The frames that do not fit one reply stay in the job for the next poll.
        "replyBudget": GCP_STREAM_REPLY_BUDGET,
    }))
    .unwrap_or_default()
}

fn cancel_body(job_id: &str) -> Vec<u8> {
    serde_json::to_vec(&json!({
        "v": AGENT_PROTOCOL_VERSION,
        "op": "jobCancel",
        "jobId": job_id,
    }))
    .unwrap_or_default()
}

/// Milliseconds, saturated: a timeout long enough to overflow `u64` ms is not one anyone meant,
/// and wrapping it would turn "effectively forever" into "immediately".
fn timeout_millis(timeout: Duration) -> u64 {
    u64::try_from(timeout.as_millis()).unwrap_or(u64::MAX)
}

/// Reads a `writeFile` reply, which succeeds with an empty body.
///
/// A non-empty body from the op is the agent's error text, not a success shape, so it is
/// surfaced as a refusal rather than ignored.
fn confirm_empty_ok(operation: &str, body: &[u8]) -> Result<()> {
    if body.iter().all(|byte| byte.is_ascii_whitespace()) {
        return Ok(());
    }
    Err(AlienError::new(ErrorData::SandboxCommandFailed {
        failure: "agentRefused".to_string(),
        reason: format!("{operation} was refused: {}", truncated(body)),
    }))
}

/// The last path segment, if it is a usable id. Used for both minted names and listed ones.
/// A live sandbox stamped with a caller's key.
struct KeyedSandbox {
    id: String,
    created: Option<chrono::DateTime<chrono::FixedOffset>>,
}

impl KeyedSandbox {
    /// Time since Google created it, by this host's clock; zero when the stamp is ahead of it.
    fn age(&self) -> Option<Duration> {
        let created = self.created?;
        Some(
            (wall_now() - created.with_timezone(&chrono::Utc))
                .to_std()
                .unwrap_or(Duration::ZERO),
        )
    }
}

/// This host's wall clock. Under test it follows tokio's paused clock, so a test that advances
/// virtual time moves the age of a sandbox too.
#[cfg(not(test))]
fn wall_now() -> chrono::DateTime<chrono::Utc> {
    chrono::Utc::now()
}

#[cfg(test)]
pub(crate) fn wall_now() -> chrono::DateTime<chrono::Utc> {
    // A paused tokio clock is the real one plus the time the test has advanced it.
    let advanced = tokio::time::Instant::now()
        .into_std()
        .saturating_duration_since(std::time::Instant::now());
    chrono::Utc::now() + chrono::Duration::from_std(advanced).unwrap_or_default()
}

/// A duplicate that is older than the window is not a race in progress: two callers each hold a
/// sandbox for one key (a broken timing assumption, or a crash between a create and its check).
/// Later callers converge on the oldest, but the younger is not deleted by anyone, so it is said.
fn warn_on_duplicates(key: &str, candidates: &[KeyedSandbox]) {
    let settled = duplicates_past_the_window(candidates);
    if settled.len() > 1 {
        warn!(
            request_key = %request_key_display_name(key),
            sandbox_ids = ?settled,
            "more than one live sandbox holds this key; callers get the oldest, the others are \
             not deleted: terminate them, or set a maximum lifetime"
        );
    }
}

/// The candidates old enough that no create for the key can still be racing them.
fn duplicates_past_the_window(candidates: &[KeyedSandbox]) -> Vec<&str> {
    candidates
        .iter()
        .filter(|sandbox| sandbox.age().is_some_and(|age| age > CONTENTION_WINDOW))
        .map(|sandbox| sandbox.id.as_str())
        .collect()
}

fn sandbox_segment(name: &str) -> Option<&str> {
    let segment = name.rsplit('/').next()?;
    is_addressable_id(segment).then_some(segment)
}

/// The hash of a caller's key that is stamped on the sandbox made for it.
fn request_key(requested_id: &str) -> String {
    use sha2::{Digest, Sha256};
    format!("{:x}", Sha256::digest(requested_id.as_bytes()))[..32].to_string()
}

/// The display name a sandbox made for a caller's key carries. Sandbox environments take no
/// labels, so the display name is the one field that is both set at create and returned by list.
fn request_key_display_name(requested_id: &str) -> String {
    format!(
        "{}-{}",
        alien_core::SANDBOX_REQUEST_KEY_LABEL,
        request_key(requested_id)
    )
}

/// What a sandbox created without a caller key is named.
const UNKEYED_DISPLAY_NAME: &str = "alienSandbox";
/// Ends the display name of every sandbox created with the pause contract (a marker left at
/// create). Sandboxes take no label and no update after create, so the name is the one record of
/// the contract that lives outside the container.
const PAUSE_CONTRACT_SUFFIX: &str = "-pm1";

fn tagged_display_name(display_name: &str) -> String {
    format!("{display_name}{PAUSE_CONTRACT_SUFFIX}")
}

fn is_tagged_display_name(display_name: &str) -> bool {
    display_name.ends_with(PAUSE_CONTRACT_SUFFIX)
}

/// Google mints numeric ids and answers 400 for anything else, so anything else is a caller's own
/// key, resolved through the display name rather than sent to Google as an id.
fn is_google_id(id: &str) -> bool {
    !id.is_empty() && id.chars().all(|c| c.is_ascii_digit())
}

/// A sandbox that is stopping or gone does not answer a key, whatever the listing still shows.
fn is_live_state(state: &str) -> bool {
    !matches!(
        state,
        "STATE_STOPPED"
            | "STATE_FAILED"
            | "STATE_DELETING"
            | "STATE_DELETED"
            | "STATE_TERMINATED"
            | "STATE_DEPROVISIONING"
            | "STATE_STOPPING"
    )
}

fn is_addressable_id(id: &str) -> bool {
    !id.is_empty()
        && id.len() <= MAX_SANDBOX_ID
        && id
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || c == '-' || c == '_')
}

/// Maps a container boot id to a numeric generation deterministically.
///
/// A caller may compare generations across processes, so this is an explicit FNV-1a rather than a
/// `Hash` impl — the same boot id must yield the same number in any build, and std's hashers
/// promise no cross-release stability. `| 1` keeps the result clear of `NO_GENERATION`.
fn generation_from_boot_id(boot_id: &str) -> u64 {
    const FNV_OFFSET_BASIS: u64 = 0xcbf2_9ce4_8422_2325;
    const FNV_PRIME: u64 = 0x0000_0100_0000_01b3;
    let mut hash = FNV_OFFSET_BASIS;
    for byte in boot_id.as_bytes() {
        hash ^= u64::from(*byte);
        hash = hash.wrapping_mul(FNV_PRIME);
    }
    hash | 1
}

/// The API's runtime states, in ours. An unrecognised one is an error rather than a default,
/// because every default here is a lie a caller acts on.
fn sandbox_state(operation: &str, state: Option<&str>) -> Result<SandboxState> {
    match state {
        Some("STATE_RUNNING") => Ok(SandboxState::Running),
        Some("STATE_CREATING" | "STATE_PENDING" | "STATE_PROVISIONING" | "STATE_RESUMING") => {
            Ok(SandboxState::Starting)
        }
        Some("STATE_PAUSED" | "STATE_PAUSING" | "STATE_SUSPENDED") => Ok(SandboxState::Paused),
        Some(
            "STATE_STOPPED"
            | "STATE_STOPPING"
            | "STATE_FAILED"
            | "STATE_TERMINATED"
            | "STATE_DEPROVISIONING"
            | "STATE_DELETING"
            | "STATE_DELETED",
        ) => Ok(SandboxState::Terminated),
        other => Err(AlienError::new(ErrorData::UnexpectedResponseFormat {
            provider: "gcp-agent-platform".to_string(),
            binding_name: operation.to_string(),
            field: "state".to_string(),
            response_json: other
                .map_or_else(|| "absent".to_string(), |state| format!("\"{state}\"")),
        })),
    }
}

/// Turns a completed operation into its response payload, or the error it reported.
fn finish_operation(operation: &str, name: &str, op: Operation) -> Result<serde_json::Value> {
    match op.result {
        Some(OperationResult::Response { response }) => Ok(response),
        Some(OperationResult::Error { error }) => {
            Err(AlienError::new(ErrorData::SandboxCommandFailed {
                failure: "operationFailed".to_string(),
                reason: format!(
                    "{operation}: operation '{name}' failed (grpc {}): {}",
                    error.code, error.message
                ),
            }))
        }
        None => Err(AlienError::new(ErrorData::UnexpectedResponseFormat {
            provider: "gcp-agent-platform".to_string(),
            binding_name: operation.to_string(),
            field: "response".to_string(),
            response_json: format!("operation '{name}' reported done without a result"),
        })),
    }
}

/// The agent's own refusal, when `:execute` relayed one. The proxy forwards the agent's status, so
/// its `PATH_NOT_FOUND` is a 404 like a missing sandbox; only a relayed body carries the agent's
/// error code after `Error Details:`. A relayed 5xx is not an answer: the command may have run.
fn agent_answer(error: &AlienError<AgentPlatformErrorData>) -> Option<String> {
    const RELAYED: &str = "Error Details: ";
    let message = super::refusal::captured_refusal(error)?;
    let details = message.split_once(RELAYED)?.1.trim();
    let code = details.split(':').next()?;
    let is_agent_code =
        !code.is_empty() && code.chars().all(|ch| ch.is_ascii_uppercase() || ch == '_');
    is_agent_code.then(|| truncated(details.as_bytes()))
}

/// Whether a client error means the sandbox is already gone.
///
/// The client wraps a 404 as `RequestFailed` and leaves the `RemoteResourceNotFound` on the
/// source chain, so the classification is read by walking that chain rather than off the outer
/// variant — a path or trace id mentioning 404 in a message never reaches this.
fn is_not_found(error: &AlienError<AgentPlatformErrorData>) -> bool {
    chain_has_code(error, "REMOTE_RESOURCE_NOT_FOUND")
}

/// Whether the proxy refused the call because the agent's reply was above its size limit: HTTP 400
/// `FAILED_PRECONDITION` with "Response size too large. Received at least N bytes.", which the
/// client reports as a conflict carrying that message. The agent budgets its replies below the
/// limit, so this means an agent that predates the budget.
fn is_reply_unreadable<
    T: alien_error::AlienErrorData + Clone + std::fmt::Debug + serde::Serialize,
>(
    error: &AlienError<T>,
) -> bool {
    const TOO_LARGE: &str = "Response size too large";
    if error.code == "REMOTE_RESOURCE_CONFLICT" && error.message.contains(TOO_LARGE) {
        return true;
    }
    let mut node = error.source.as_deref();
    while let Some(current) = node {
        if current.code == "REMOTE_RESOURCE_CONFLICT" && current.message.contains(TOO_LARGE) {
            return true;
        }
        node = current.source.as_deref();
    }
    false
}

/// The HTTP status of the response a client error records on its chain, if any layer has one.
fn http_status(error: &AlienError<AgentPlatformErrorData>) -> Option<u16> {
    let mut context = error.context.as_ref();
    let mut layer = error.source.as_deref();
    loop {
        if let Some(status) = context
            .and_then(|context| context.get("http_status"))
            .and_then(serde_json::Value::as_u64)
        {
            return u16::try_from(status).ok();
        }
        let current = layer?;
        context = current.context.as_ref();
        layer = current.source.as_deref();
    }
}

/// Whether a 403 is Google refusing for lack of an IAM permission. Other 403s (an API that is
/// not enabled, a policy block) are not fixed by granting a permission set, so they must not be
/// described as that.
fn is_permission_denied(error: &AlienError<AgentPlatformErrorData>) -> bool {
    if http_status(error) != Some(403) {
        return false;
    }
    let text = super::refusal::response_text(error)
        .unwrap_or_default()
        .to_lowercase();
    text.contains("permission")
        && !text.contains("service_disabled")
        && !text.contains("has not been used")
}

/// Whether the API answered a request to a paused sandbox with its "resume has been initiated"
/// 503: the request itself woke the sandbox, which is what was wanted, not a failure.
fn is_wake_in_progress(error: &AlienError<AgentPlatformErrorData>) -> bool {
    http_status(error) == Some(503)
        && super::refusal::response_text(error)
            .is_some_and(|text| text.contains("resume has been initiated"))
}

fn chain_has_code<T: alien_error::AlienErrorData + Clone + std::fmt::Debug + serde::Serialize>(
    error: &AlienError<T>,
    code: &str,
) -> bool {
    if error.code == code {
        return true;
    }
    let mut node = error.source.as_deref();
    while let Some(current) = node {
        if current.code == code {
            return true;
        }
        node = current.source.as_deref();
    }
    false
}

/// The error for a reply the proxy could not return. Not retryable and not "unknown": the call
/// reached the agent, and running it again returns the same oversized output.
fn reply_too_large(
    operation: &str,
    error: AlienError<AgentPlatformErrorData>,
) -> AlienError<ErrorData> {
    error.context(ErrorData::SandboxCommandFailed {
        failure: "outputTooLarge".to_string(),
        reason: if operation == READ_FILE {
            format!(
                "{operation}: the file is larger than one call can carry on this cloud and the \
                 sandbox image predates paged reads, so rebuild it with the current agent"
            )
        } else {
            format!(
                "{operation}: the sandbox's reply was larger than one call can carry on this \
                 cloud; the sandbox image predates the output budget, so rebuild it with the \
                 current agent"
            )
        },
    })
}

/// A body short enough to sit in an error message without carrying a whole response into it.
fn truncated(body: &[u8]) -> String {
    const LIMIT: usize = 200;
    let text = String::from_utf8_lossy(body);
    let text = text.trim();
    if text.len() <= LIMIT {
        return text.to_string();
    }
    let end = (0..=LIMIT)
        .rev()
        .find(|at| text.is_char_boundary(*at))
        .unwrap_or(0);
    format!("{}…", &text[..end])
}

#[cfg(test)]
#[path = "gcp_agent_platform_tests.rs"]
mod tests;
