# Image startup

New AWS, GCP and Azure images assembled by Alien save the original OCI ENTRYPOINT, CMD, USER,
environment and working directory in root-owned metadata. The agent runs as
root with uid-split isolation and starts that command before serving session
operations. Root and absent USER, where bounded root is supported, get Docker's
default capabilities without NET_RAW; non-root image processes get none. Exec and jobs retain their non-root
identity, zero capabilities and no_new_privs. Image exits appear in health and
never trigger a restart.

The internal ALIEN_SANDBOX_IMAGE_COMMAND=true package marker enables this
contract. A package carrying it must have saved USER metadata and a root agent;
invalid configuration fails startup. Released packages without the marker retain
their previous startup and identity semantics. AWS selects the marker only for
declarations with inspected USER metadata. New bundles save startup metadata in
every egress mode; saved S3 declarations do not opt into the new contract.

New AWS image code waits for Run, so it is never part of the build snapshot.
`none` installs the guest-wide guard and verifies the denying network path before
boot. `internet` additionally waits for its gateway identity. Non-root `allow`
images wait for Run without a guest firewall; root `allow` images are refused at
plan time because they have no connector. Released supervisor declarations keep
their existing egress rules; rebuilding a root image in those direct-cloud modes
is also refused.

Repackaging an agent image preserves its saved original command and USER, rather
than nesting another agent as the image command. An unchanged final agent layer
is kept once. Legacy packages without original USER metadata remain deployable
unchanged; rebuilding them requires the original base image. Repackaging also
refuses an identical agent layer beneath later overrides, because the image
builder cannot represent that repeated layer correctly.

New builds inspect prebuilt OCI references as well as Dockerfile outputs. GCP and
Azure bases then use the normal agent assembler; Local keeps an immutable Docker
image ID. The resolved original USER drives planning, including explicit root refusal on
Local, root refusal on Kubernetes with `allow` egress, and root refusal on AWS modes without a connector. Images without
USER retain the released Local/Kubernetes behavior: non-root uid 65534 and no new
image boot contract. AWS images without USER also retain their released non-root
contract when no connector is present (including unrestricted egress). With an AWS
connector, on GCP, and on packaged Azure, absent USER selects root boot. The AWS
`internet` declaration plans a gateway even before deployment adds its resources;
build selects root accordingly. Deployment refuses a target that cannot host the
gateway. Unrestricted and legacy direct policies keep their connector-free behavior.
Existing AWS S3 bundles keep
their released startup behavior; rebuild from an OCI base to select the new image
contract. Azure catalog builds keep their native path and emit a warning because the
catalog does not expose the original USER/command for inspection. Native exec
may run as root there. Saved native releases remain deployable unchanged.

# Azure native-file transport

Azure packages use `ALIEN_SANDBOX_AUTHORIZATION=native-file`. Before boot code
starts, the agent replaces `/opt/alien/native-token` with a random per-boot
credential, owned by root with mode 0600. The binding reads it through Azure's
authenticated native file API and sends bearer-authenticated requests to the
agent's published HTTPS port. It never runs a native shell command: Azure's
native exec can grant capabilities beyond those available to the image process.
The token grants access only to this sandbox's agent, never to cloud APIs.

The agent initially reports `awaiting-network-verification` and refuses session
operations. After the binding verifies the provider's policy, it sends an
authenticated `POST /v1/activate`. Activation starts the saved command once;
repeated activation never restarts it. A resumed process keeps that state, and a
fresh boot needs activation again after the provider policy is checked.

Exec, jobs and files use the shared agent protocol. Missing or invalid tokens
are refused before session operations. A fresh boot replaces the token; a
resume preserving the process keeps it. Create-time user environment and gateway
proxy settings remain defaults for boot and session commands; agent settings
are reserved. Source-built Azure releases select this transport automatically.
The controller switches the image and transport together after Azure reports the
replacement disk Ready. Each new agent session persists
`alienAgentTransport=native-file-v1` in authenticated provider metadata. Operations
select the session transport from that marker, so an upgraded binding can reconnect
to legacy native sessions and a rollback binding continues using the agent for
packaged sessions. An unknown marker is refused; an agent failure never triggers
native exec.

# Released supervisor declarations

Released stacks may contain `privilegedSupervisor` with a `commandUid`. The
serialized field remains supported so those stacks can deploy, upgrade and delete
without changing identity or egress behavior. New Rust and TypeScript builders
no longer expose it. New image startup uses the saved OCI USER automatically.
The legacy enforcement behavior below applies only to those saved declarations.

Alien's agent is the privileged entrypoint. Before it serves requests or starts
image code, it installs a default-deny IPv4 nftables policy for the declared command uid,
prepares the declared
command identity, and reduces its own capabilities. The image's OCI Entrypoint
and Cmd then run as that identity. Exec, detached jobs, and services reached by
preview also run as that identity. A caller cannot choose the uid or change the
startup policy through an exec environment.

Commands have zero effective, permitted, inheritable and ambient capabilities,
an empty capability bounding set, and `no_new_privs`. They cannot regain privilege
through a setuid executable or file capability. An inherited seccomp filter denies
IPv6 sockets, io_uring socket creation, and alternate syscall ABIs. AWS MicroVMs
have an IPv6 default route, but their IPv6 netfilter tables are unavailable;
blocking IPv6 per command preserves the agent's AWS transport.

AWS cloud egress remains open. Native nftables uid matching restricts command
traffic while preserving the root traffic AWS needs to initialize its internal
transport after image restore. The iptables owner extension is unavailable on
the guest kernel. This mode creates no egress connector, proxy, or
firewall resources. AWS's extra capability grant is an implementation detail;
released declarations retain their serialized supervisor setting and command uid.
AWS accepts only `ALL` in `AdditionalOsCapabilities`; named capabilities such
as `NET_ADMIN` are rejected by the image API. Omitting the grant leaves out
`NET_ADMIN`, so the agent cannot install its firewall. See the
[AWS capability contract](https://docs.aws.amazon.com/lambda/latest/dg/microvms-images.html#microvms-images-os-capabilities).

Before creating worker threads, the supervisor reduces its effective, permitted,
and bounding sets to Docker's default capabilities without `NET_RAW`, plus
`NET_ADMIN` when it installs guest network rules. The image spawn primitive
always removes `NET_ADMIN`; it retains the common root set so a supervisor can
start workers under other uids. Backends without guest network rules need only
the common root set. It clears ambient and inheritable capabilities and sets
`no_new_privs`. Missing required capabilities fail startup. Seccomp installation after
`no_new_privs` needs no extra capability. The legacy `allowDomains` mode also uses
`SYS_ADMIN` during bootstrap to replace AWS's read-only `/etc/hosts` mount; that
capability is removed before worker threads or guest code start. Legacy image
commands, exec, and detached jobs receive zero capabilities in all five sets.

`deny` grants commands no routed egress or DNS. `allowDomains` resolves the declared
names before starting commands, pins public IPv4 addresses in `/etc/hosts`, and
permits traffic only to those addresses. Commands cannot send DNS queries, including
to a loopback resolver. AWS snapshots these addresses into the image version. Rebuild and redeploy the
image to refresh them; restarting or resuming a session retains the pinned addresses. This is an IP allowlist: other hostnames or services sharing an
allowed IP are reachable. Wildcards and IPv6-only destinations are unsupported.
`allow` permits public IPv4 egress and the configured DNS resolvers, while denying
private/link-local destinations. Loopback services and replies to inbound agent or
preview connections remain available in every policy.

Remote raw cloud grants are refused for this mode: their holders could select a
retained image version with a different uid or policy. Use an ordinary workload
binding, which selects the active version.

Local, Kubernetes, Azure, and GCP currently refuse this opt-in at plan time. Local
uses Docker exec and Kubernetes runs a capability-free agent; neither can honor
this supervisor contract today. Their ordinary sandbox behavior continues to work.

## Build a compatible bundle

The agent programs nftables through native netlink; the image needs no `nft` or
`iptables` executable. The kernel must support IPv4 nftables and the bootstrap
process needs `NET_ADMIN`. Older bundles cannot enable this setting: startup fails
unless they preserve the base image's OCI command as root-owned metadata.

Managed gateway images on AWS set `ALIEN_SANDBOX_EGRESS_RUN_HOOK=true`. This
defers firewall installation until the authenticated Run hook, allowing the
platform to finish restoring its snapshot first. Until installation succeeds,
health reports `awaiting-run-hook`, token installation and session operations
are refused, and the image command remains stopped. The hook installs the same
rules with native netlink. A cgroup socket-creation program tags the agent and
its descendants independently of UID. Trusted agent sockets override that tag;
provider restore processes remain outside the cgroup. The guest cgroup mount is
read-only before guest code runs, and guest capabilities cannot change socket
marks or remount it writable. An inherited seccomp filter denies BPF, including
program detach through a writable subtree mounted in a new user namespace.
Provider mounts stay writable so suspend can freeze the workload. This preserves provider DNS,
metadata and ingress across snapshot restore while filtering guest root and every
UID it creates. Missing cgroup/BPF support prevents startup. The external network boundary remains
required even if guest root is compromised. Internet mode then waits
for its token and network self-check before starting guest code. Other backends
install the firewall at process startup by default. Legacy object policies keep
their existing startup behavior.

The authenticated Resume hook clears readiness and repeats the path checks before
accepting session operations. Checks include supervisor TCP to `1.1.1.1:443` and
UDP DNS to `8.8.8.8:53`, plus a child with the command's exact UID/GID and zero
capabilities. The child checks metadata HTTP at `169.254.169.254:80`, public HTTP,
and unmarked UDP DNS; only the synthetic local DNS answer is accepted. Supervisor
metadata stays available to the platform's restore path. A failed check leaves
session routes closed; a later successful Resume can recover. Resume verifies
the installed identity against the gateway's current policy, so renewal may arrive
before or after the hook. A rejected identity waits for renewal. Session requests
wait up to 15 seconds for lifecycle checks, and early identity delivery waits for
Run to install routing. Health reports `verifying-egress-path` during checks.

Gateway-mode command listeners cannot reply to external inbound connections.
Otherwise an incoming socket would provide an uninspected outbound channel.
Reach previews through the agent's loopback path. System/control listeners retain
their own return traffic. Released legacy object policies retain their existing
inbound-reply behavior.

Pull the intended ARM64 base image, then package it with the inspected command:

```sh
docker pull --platform linux/arm64 example/sandbox:1
cargo run -p alien-build --example sandbox-bundle -- \
  --agent-binary ./alien-sandbox-agent-arm64 \
  example/sandbox:1 ./bundle.zip
```

The binary must be built for ARM64 Linux. `--agent-image <reference>` can replace
`--agent-binary <path>`. The bundle copies the inspected image command, environment,
and working directory to `/opt/alien/image-command.json`, owned by root and outside
the command-writable session directory. Keep bundles containing image environment
metadata private; the command-image writer can instead copy metadata from an
access-controlled image. An S3 declaration retains legacy startup. Build from the
OCI base through the normal build path to inspect USER and select the new contract.

## Validation

`cargo test -p alien-sandbox-agent` exercises the irreversible uid/capability drop,
IPv4 socket availability, denied IPv6/io_uring operations, and execution of saved
image commands with their image environment. `cargo test -p alien-core --lib
resources::sandbox` checks plan-time backend refusals and declaration-owned identity.
`cargo test -p alien-sandbox-agent --test privileged_supervisor -- --ignored`
runs the IPv4 allowlist, DNS denial (including loopback), rule-mutation refusal,
image identity, and command cancellation checks in a private Docker network
namespace, including replies from an unprivileged preview job to a host client
across the Docker bridge. It requires local Linux Docker with NET_ADMIN and internet access.

Live qualification must additionally run this agent on a MicroVM, verify allowed
IPv4 traffic and denied traffic to another address, attempt to change OUTPUT rules
through exec, and verify the image command's uid and capabilities. Delete all probe
resources afterward.

The ignored agent unit test
`gateway_egress::guest_network_tests::root_and_child_uids_keep_redirects_and_cannot_escape`
runs the native cgroup and nftables code in a disposable root MicroVM or
a privileged container with private network, mount and cgroup namespaces. It proves
TCP and DNS redirection for root, uid 2000 and uid 60000, and refusal of mark changes
and cgroup escape. It changes the VM's firewall and cgroup mounts; never run it on
a shared host. Set `ALIEN_ROUTING_RESUME_BARRIER=/tmp/routing-go` to run two rounds:
after the first, the test writes `/tmp/routing-go.ready`; suspend and resume the
MicroVM, then create `/tmp/routing-go` to release the second round. Both rounds
must pass within three minutes. Delete the disposable VM afterward. This test
qualifies routing, not the external gateway policy or full boot contract.

Health includes an `imageCommand` object with `status` (`notConfigured`, `pending`,
`empty`, `running`, `exited`, or `failed`). An exit records `code` or `signal` and
is logged without restarting the image process. Once network checks pass, spawn
must complete before a session operation proceeds, but the agent does not wait
for application readiness. Released images that never configured command startup
retain `notConfigured` until rebuilt with startup support.

## Control callers

New packages distinguish all image descendants from the provider, independently
of UID. AWS endpoint requests (including egress delivery) and build/lifecycle
hooks are legitimate callers. Remote requests are scoped by the provider's
endpoint authentication; local AWS provider sockets must be established
and have a kernel-reported mark of zero; the provider proxy uses its own nonroot UID. The agent's cgroup assigns a
nonzero mark to every guest socket and guest code cannot change it. A missing
socket/mark or failed diagnostic refuses the request. AWS packages without a gateway
install the same cgroup marker, without adding network redirects. The existing netlink
library reads the mark without needing access to provider process descriptors.

GCP uses the external authenticated `:execute` proxy and has no legitimate
in-container control caller. New packages without the AWS guest cgroup refuse
all local transport callers. Released packages that can only run the non-root
exec identity retain their UID check. Azure uses the per-boot native-file
credential; Local/Kubernetes use signed capabilities. Health/readiness expose
no session operation and remain unauthenticated.

## Upgrade order

Explicit non-root GCP images whose boot UID already matches exec, and ordinary
Local/Kubernetes images, omit `imageUser` from new releases. GCP images without
USER boot as root and retain `imageUser: 0`: old strict readers reject them.
Newly inspected AWS images retain `imageUser` when they select the new contract,
including non-root images: their agent needs privileged bootstrap to distinguish
provider control callers from guest code. Deployment derives the capability grant
from this inspected metadata. Root and supported absent-USER releases retain
`imageUser: 0`. AWS images without USER and without a connector omit the marker
and keep legacy startup and capabilities. Upgrade managers/deployment agents
before publishing any AWS image selecting the new contract or any root image. An old strict reader rejects these releases before it can deploy a bundle
without the required startup privileges. Saved AWS S3 releases remain unchanged.

In the reverse upgrade direction, older CLIs (including released v3.3.39 and
v3.3.40) omit `imageUser`. A new packages builder preserves the command metadata
but does not bake privileged activation into the AWS bundle. Deployment injects
activation and grants capabilities together, so old releases keep the released
legacy startup path. This also applies to declarations generated directly from
TypeScript. Rebuild with an updated CLI to adopt OCI USER startup.

Integrations pinning the packages builder must update calls to `write_bundle`:
it now takes the inspected `BaseIdentity` as its fourth argument. Inspect the
same base image used by the bundle; do not synthesize an identity from release
metadata that an older CLI may omit.

Azure OCI packages always need the new reader, including non-root bases: the
packaged container runs a root agent and native exec would no longer preserve
the command identity. Upgrade managers/deployment agents and runtime clients
before publishing Azure agent images. Native/catalog releases omit `agent` and
retain their existing decoding and execution path. Catalog images cannot be
inspected and warn at build time; native exec may run as root. Use an inspectable
OCI image for the new non-root exec contract.

Runtime clients from before agent transport cannot decode `agent: true`. Rollback
requires restoring a native image and its binding together; never point an old
native client at an agent image. Session transport labels keep agent-aware
clients on the transport chosen when each session was created, including when a
newer client reconnects through an older native declaration.

Remove calls to the former TypeScript `privilegedSupervisor()` method or Rust
`privileged_supervisor` builder field. Use OCI USER to choose the boot identity.
Saved declarations retain their serialized compatibility field and existing
command-identity/egress behavior; rebuilding adopts the new image contract.

## Kubernetes root boot

A root image (`USER 0`) runs on Kubernetes when egress is `internet` or `none` and the
RuntimeClass is a verified sandboxed one. `allow` and `allowDomains` are refused at plan time:
nothing outside the pod enforces them. Non-root images behave exactly as before.

The pod runs the agent as uid 0 with `drop: [ALL]` plus the boot set that AWS uses
(`IMAGE_ROOT_CAPABILITY_SET` in `alien-core`; never NET_ADMIN, SYS_ADMIN or NET_RAW), seccomp
`RuntimeDefault` and `allowPrivilegeEscalation: false`. The agent starts the image ENTRYPOINT with
that set; commands and jobs run as a fixed non-root uid with no capabilities and no_new_privs.

`RuntimeDefault` seccomp blocks `unshare` without SYS_ADMIN, so the private mount namespace used
elsewhere is unavailable. An init container (same image digest as the sandbox container, uid 0, no
capabilities, read-only root filesystem) copies the agent and `/opt/alien` into volumes, and the
sandbox container mounts them read-only with `subPath`. The agent checks `/proc/self/mountinfo` at
startup and fails closed when a mount is missing or writable. Image code running as root cannot
write, rename, remount or ptrace them (the agent is non-dumpable).

Pod Security: set `sandbox.namespace` in the chart. That namespace needs the `baseline` level
(root plus these capabilities is not `restricted`); every other Operator pod stays `restricted`.
Create and label it first, because Helm fails with `namespaces "<name>" not found` otherwise:
`kubectl create namespace <name> && kubectl label namespace <name> pod-security.kubernetes.io/enforce=baseline`.
A pre-install hook creates a probe pod and fails the install with the namespace and fix when the
namespace rejects root boot.

API server target: the Operator reads the `default/kubernetes` Service and EndpointSlice and gives
the pod `ALIEN_SANDBOX_MUST_DROP_KUBE_API` (ClusterIP and endpoint addresses with ports). The
startup gate probes each and fails closed, with no ENTRYPOINT, when the target is missing. The
chart creates a Role and RoleBinding in the `default` namespace (get on those two named objects).
An installer that cannot write to `default` makes sandboxes refuse, with an error naming the
missing target.

NetworkPolicy enforcement: the install is refused until the cluster enforces NetworkPolicy (a
probe checks it with live traffic). On EKS Auto Mode, enforcement is off until you apply a
ConfigMap `amazon-vpc-cni` in `kube-system` with `enable-network-policy-controller: "true"`; the
NodeClass `networkPolicy` field only sets the default. The probe's failure message names this step.
A policy can still load about one second after a pod's container starts, so the agent, before it
starts the ENTRYPOINT (root or non-root image), proves the restriction. Each round tries the
cluster API and `1.1.1.1:443`, which must time out. A timeout also looks like a
network that is not ready, so a round counts only with a control: in `internet` mode the gateway must
connect in the same round; in `none` mode nothing may be used as a control, so the pod must have an
address and a route and every blocked attempt must time out (ENETUNREACH and the like fail closed),
which still relies on the CNI's own ordering. It starts the workload after three such rounds; if they
do not come within 30 s it exits with an error naming NetworkPolicy enforcement. For the sandbox's
lifetime PID 1 repeats the blocked check every 30 s; if a blocked destination connects it reports why
(stderr, termination log) and exits, which ends the workload. Sandbox pods never mount a service
account token. On AKS use Azure CNI powered by Cilium, or Calico: Azure NPM programs its rules after
the pod starts. Optional hardening: a dedicated sandbox NodePool with NodeClass
`networkPolicy: DefaultDeny`, and security groups or a host firewall that block node IPs; neither is
required.

Preview serves ports 8080, 8081 and 8090 over HTTP and WebSocket. The capability travels in
`X-Alien-Preview-Capability` (optionally with `X-Alien-Preview-Port`); the caller's own
`Authorization` header reaches the workload unchanged.

Limits: on Kubernetes, the metadata address may stay reachable; the agent refuses to start if any credential or instance identity can be obtained from it. The own node's kubelet port (10250) stays reachable from a pod because many CNIs never
filter pod-to-own-node traffic; it requires authentication. The layered agent is amd64 only, so a node selector for another architecture is refused
at plan time ("schedule sandboxes on amd64 nodes"); arm64 sandboxes on Kubernetes are not
supported yet. There is no pause: an idle session keeps its pod's CPU and memory on the node until
it is terminated or reaches its deadline.

## Kubernetes node consolidation

A claimed sandbox pod carries `karpenter.sh/do-not-disrupt: "true"` and
`cluster-autoscaler.kubernetes.io/safe-to-evict: "false"`, so node consolidation and scale-down do
not evict a live session; idle pool pods carry neither and stay evictable. With no
`maxLifetimeSeconds` declared and no `timeoutMs` on the create, a session has no deadline, so the
annotations keep its node until the session is terminated. What that means for node replacement
depends on the platform:

- **EKS Auto Mode:** NodeClaims get a 24 h termination grace period by default, so AMI drift and
  the 336 h node expiry still end a session within about 24 h.
- **Self-managed Karpenter:** with no `terminationGracePeriod` on the NodePool, a node that is
  being replaced stays half-drained for as long as the session runs.
- **GKE Autopilot:** honours the annotation for at most 7 days, and not on Spot nodes.
- **GKE Standard:** the annotation stops autoscaler scale-down only; cluster upgrades ignore it.
- **AKS:** the cluster autoscaler honours `safe-to-evict`; node image and Kubernetes upgrades
  drain nodes without reading it (not checked on a live cluster).

To bound how long a session can hold a node, set a node termination grace period on the NodePool
rather than a default session lifetime. Do not add a PodDisruptionBudget for sandbox pods: a budget
blocks the drain with no deadline.

## Kubernetes Operator restarts and capacity

The sandbox broker runs inside the Operator pod. While the Operator restarts (for example on every
release), sandboxes keep running, but calls to the broker fail with a retryable
`REMOTE_SERVICE_UNAVAILABLE` error for up to about a minute. The bindings do not retry for you;
retry the call. A create whose connection failed after the request was sent is not retryable
(`SANDBOX_OUTCOME_UNKNOWN`): the broker may already have claimed a pod, so list sessions before
creating again. Size nodes for the warm pool plus live sessions: one 4-vCPU Kata node held about
three default sandbox pods (2Gi each plus about 600Mi runtime overhead).

## Bootstrap file protection

Before any image code starts, the agent creates a private mount namespace and
bind-mounts its executable and `/opt/alien` read-only. Ancestor directories are
mount points too, preventing replacement by renaming a containing directory.
Writes fail with EROFS; renaming a mounted path fails with EBUSY. The root image
has no SYS_ADMIN and cannot remove these mounts. The released executable is
statically linked, so replacing a guest dynamic loader cannot replace its next
boot. The agent disables dumpability so guest root cannot recover its original
mount namespace or writable descriptors through `/proc`.

AWS and Azure provide SYS_ADMIN during bootstrap. GCP does not: a short-lived
helper writes identity UID/GID maps for the agent's private user/mount namespace,
then exits before the runtime starts. The image retains its original numeric
identities and bounded capabilities. Failure to establish either protection
stops startup. The gateway opens its CA bundle before protection and retains that
single writable descriptor for authenticated trust updates; image processes do
not inherit it.

GCP pause/resume retains the process, boot ID and disk contents in the live
qualification, including these mounts. A fresh container must repeat protection
before image startup. Azure persists the custom session disk, so protecting the
next boot's executable is required independently of the current process.

## Azure preview, jobs, lifetime and identity

- **Preview.** The agent's HTTPS port is published anonymously, so the agent is the only gate:
  `preview(id, port)` asks it (`previewGrant`, over the boot-token connection) for a capability
  bound to the sandbox, this boot, one declared port and an expiry of at most 15 minutes. The
  binding returns the agent port route plus `x-alien-preview-capability` and
  `x-alien-preview-port`; the caller's own `Authorization` is forwarded to the workload
  untouched, and the capability headers are never forwarded. The per-boot key lives only in the
  agent's memory. The platform's own port authentication (anonymous, or Entra ID for an object id
  such as a service principal) cannot be the gate: the edge removes `Authorization`.
  The agent's port is reachable from the internet; a request without a valid capability is
  refused before any connection to the workload is opened.
- **Jobs.** `start_job`, `poll_job` and `cancel_job` use the agent's job registry, which outlives
  the client that started a job, so another process can poll it. Catalog images, which run
  without the agent, refuse them.
- **Lifetime.** Azure has no wall-clock ceiling of its own. A sandbox gets a deadline only from
  `timeoutMs` on its create request, the declaration's `maxLifetimeSeconds`, or a gateway
  identity's expiry (the earliest applies); the binding stamps it as `alienExpiresAtMs`, every
  binding verb refuses a sandbox past it, and the controller's reaper deletes it in groups where a
  declared ceiling or a gateway applies. With none of these a sandbox lives until it is deleted,
  as before. Preview capabilities end no later than the sandbox's deadline, and a resumed sandbox
  gets new ones.
- **Idempotent create.** Azure assigns ids and two identical creates make two sandboxes, so
  `get_or_create` labels a sandbox with a hash of the requested id and looks for it first; two
  racing creates converge on the oldest.
- **Identity.** The platform's managed-identity variables (`IDENTITY_ENDPOINT`,
  `IDENTITY_HEADER`) are removed from the boot and command environments.

Azure clients cache the HTTPS client and boot credential per session. The first
operation activates the boot after checking provider policy. A definitive 401
refreshes the native-file credential; only a changed credential permits one
activation and replay. A connection failure before delivery, or a 404 from a stale
port route, discards the cached route and permits one retry. Timeouts, response
resets and other ambiguous failures discard the cache for the next call but never
replay a command. Server errors also never replay commands. Ordinary commands retain the provider policy check without fetching
the route or credential again. Query `session_capabilities(id)` in Rust, or
`capabilities(id)` in TypeScript/Python, when reusing a session across upgrades;
no-argument capabilities describe new sessions from the current binding.

## Azure egress `none` limits

Under egress `none`, Azure sandboxes can still resolve DNS names through the platform resolver, but they can't open connections.

## Process lifecycle

Boot commands receive HOME from their passwd entry (or `/`) and the container
HOSTNAME unless the image or create-time environment overrides them. Exec, job
and interactive commands receive HOME and USER: the image's own value when its
saved config sets a usable (non-empty, NUL-free) one, otherwise the exec uid's
passwd entry (HOME `/` when the entry has no home or there is none, and no USER
without a usable name). A value the caller passes with the command wins.
On Azure, commands also inherit the agent's own environment (the create-time
environment and whatever the runtime sets), so a HOME or USER there wins over
the image and passwd values, though not over one the caller passes.
Each boot command owns a process group. On SIGTERM or SIGINT the agent stops serving,
sends SIGTERM to that group, allows two seconds, then sends SIGKILL and collects
the leader. If the leader exits earlier, health reports its exit immediately,
but the agent retains that one exited child until shutdown to reserve the process
group ID. Surviving workers still receive TERM, and a reused group ID can never
receive a stale signal. The agent never restarts it. Descendants that deliberately leave the
process group are outside this forwarding contract; container shutdown ends
those processes too.

When the agent is PID 1 it also collects adopted children. Direct commands are
registered atomically with spawn, so this collector cannot consume exit statuses
that exec, jobs, boot monitoring or network checks are still waiting for.

The CI privileged job also runs the required ignored library security checks through
`scripts/test-sandbox-agent-security.sh <library-test-binary>`. The script verifies
namespace isolation before cgroup or firewall changes, checks that each exact
test exists, and removes its container/image on exit. No test mutates the runner
network or cgroup mounts.

## Raw device protection

AWS and Azure place the agent and every image/exec descendant in a guest cgroup
before accepting operations. Its device filter denies reading, writing and
creating block devices, including provider-supplied nodes and nodes anywhere in
the image filesystem. The provider remains outside this cgroup for restore and
native control operations. The guest cgroup mount is read-only and an inherited
seccomp filter denies BPF operations, so guest root cannot remove the device
filter. AWS and Azure require cgroup2 with CGROUP_BPF; missing support stops
startup. The root capability grant is unchanged, but loop devices, blkid/fdisk,
and device mapper no longer work for guest root.

Only these character devices remain available: null (1:3), zero (1:5), full
(1:7), random (1:8), urandom (1:9), tty (5:0), console (5:1), ptmx (5:2), and
pts (136:*). Devices outside this list, including `/dev/fuse`, `/dev/net/tun`,
`/dev/kmsg` and `/dev/ttyS*`, are denied for read, write and creation. Raw SCSI sg,
bsg, NVMe generic ng, and every other character device are denied for reads,
writes and mknod, including nodes the image already contains. Ordinary terminal
I/O and PTY allocation remain supported.

GCP's sandbox kernel exposes no block devices and rejects block-node creation in
live qualification; its provider device boundary remains required. The agent's
private user namespace does not grant control over provider devices.

# GCP Agent Platform sandboxes

Sandboxes run under gVisor. The image's ENTRYPOINT starts once per boot as the image's OCI `USER`
(`start_from_with_env` resolves the saved USER against the image's passwd and group files). It is
root, with Docker's default capabilities minus NET_RAW, only when the image sets no user or sets
root; an image with a non-root USER starts as that user with no capabilities. Exec and jobs always
stay non-root. Sandboxes not declared `internet` use the project's
default network placement. Alien's own calls go through `:execute`, which Agent Platform sends to
the FIRST port the template declares, so the template lists the agent's port (8971) first and the
declared preview ports after it.

Preview is owner access; see "Preview on GCP" below. `preview(id, port)` asks the agent over
`:execute`, with the caller's own credentials, for a capability signed for that one sandbox, port and
boot (at most 15 minutes, never past the sandbox's deadline), then signs the edge's JWT as a
setup-created identity that holds the execute verb on the engine, and returns the sandbox's own edge
host with `/v1/preview/<port>`. The edge consumes `Authorization` for its JWT, so the caller puts its
own bearer in `x-alien-caller-authorization` (the field `callerAuthorizationHeader`) and the agent
hands it to the workload as `Authorization`. A WebSocket upgrade is refused by the edge unless its
credentials are offered as subprotocols, so a client offers the app's own protocol first and then the
contract's `subprotocols` list, in order, and still sends the `x-alien-*` headers. A client that can
only set headers cannot open a WebSocket on this backend. The agent keeps the client side of an
upgraded stream open for a quarter second after the workload closes, because the edge loses the last
frame (the close reply) of a daemon that drops the connection at once.

The edge JWT lives 300 seconds, so `expiresInSeconds` is the shorter of the grant and the JWT,
measured when the answer is built, and a caller asks again before it ends.

Deployment requirements for preview: the sandbox is declared Frozen, so setup creates the signing
identity next to the engine and passes it to the template controller through the import data; the
controller publishes it, with the declared ports, in the binding a deployed app reads. Setup lets
only the permission profiles that hold `sandbox/execute` on the sandbox sign as that identity. A Live
sandbox with preview ports is refused at plan time, and so are preview ports that no profile holds
`sandbox/execute` for. A manager-resolved (remote) binding refuses `preview()` with a message saying
so, because its lease cannot sign the edge credential. The calling identity needs `sandbox/execute`
to preview and `sandbox/management` to create sandboxes.

Limits the plan refuses with a message, rather than discovering them at the first session:
- a disk above the platform's ephemeral-storage cap (8 GiB disk, 10 GiB ephemeral storage);
- a per-sandbox outbound policy on a sandbox declared `none`: a runtime policy at create and
  `update_egress` need a sandbox declared `internet` (see "Egress on GCP");
- a preview port equal to the agent's own (8971);
- an idle pause policy. Google has no idle policy and Alien does not watch for idleness there;
  pause the sandbox explicitly with `pause()` instead.

`pause()` and `resume()` keep the sandbox's memory and running processes (`pause_resume` is on).
A new sandbox leaves a marker as soon as it is created, and `pause()` refreshes it: a short
`/bin/sh` command writes the container's generation to `/dev/shm/.alien-pause-generation` (`/tmp`
where an image has no `/dev/shm`), outside the session root so that tidying the working tree
cannot delete it. `/dev/shm` is memory, so the file survives exactly when the memory does, and a
container that replaces the sandbox has no such file. A sandbox created with this contract has a
display name that ends in `-pm1`; Google cannot change a name after create, so that tag is the
record, outside the container, that a marker belongs there. `resume()` reads the marker back and
fails with `SANDBOX_MEMORY_LOST` (not retryable) when a tagged sandbox has none, or when the marker
differs from the container that answers. This holds in whatever state the sandbox is in: a running
sandbox whose container Google replaced, with no pause at all, gets `SANDBOX_MEMORY_LOST` from a
routine `resume()`, and so does one that a request woke into a replaced container before `resume()`
was called. A read that fails for another reason, including an image whose marker script cannot
run, is reported as that failure (`pauseMarkerFailed`, `pauseMarkerUnreadable`), not as lost memory.

The marker is best effort at create, and that has false reports as its price:
- An image with `/bin/sh` where neither `/dev/shm` nor `/tmp` is writable, or where three writes
  fail for a passing reason, only logs a warning at create. The sandbox is returned and tagged, has
  no marker, and every later routine `resume()` on it, even a healthy running one, reports
  `SANDBOX_MEMORY_LOST`. Pause first (which writes the marker again), or recreate.
- An entrypoint or workload that wipes `/dev/shm` or `/tmp` removes the marker the same way, and
  the next `resume()` reports `SANDBOX_MEMORY_LOST` although the memory was kept.
- The first marker is written after the sandbox settles. A second caller that reaches the sandbox
  by key about 20 seconds after its create time can get it before the marker exists, and its
  `resume()` then reports `SANDBOX_MEMORY_LOST`. Retrying after the create finishes succeeds.
A sandbox created before this contract has no tag:
`resume()` on it is a no-op while it is running, and a marker is checked only if one exists.

Pause in one process and resume in another are checked the same way.
On Google Cloud, pause and resume talk to the sandbox's agent to check that memory survived, so the
caller needs `sandbox/execute` (or `sandbox/remote-execute`) as well as `sandbox/management`. A
caller with lifecycle access only wakes the sandbox with `:resume` and then gets an error naming
the missing set; the permission cannot be checked before the call.
Any request to a paused sandbox, a command or a preview call included, wakes it: Google offers no
way to turn that off, so a paused sandbox stays paused only while nothing talks to it. A
`resume()` after such a wake returns once the sandbox answers, and still checks the marker.
Whether the sandbox's maximum lifetime keeps counting while it is paused is Google's rule and is not
tested; a sandbox that expired while paused reports `sandboxTerminated` from `resume()`.

Images must be linux/amd64 and their container must keep running in the foreground: a template
whose container exits stays PROVISIONING for a long time and then reports FAILED with no reason.
Alien stops the create at the FAILED state and names this as the likely cause.

## Where a GCP sandbox image lives and who can change it

On GCP a sandbox runs from an Artifact Registry repository in the customer's project, pinned by
digest. Alien's management identity can upload and tag images in that one repository; it cannot
delete them, read other repositories or read customer data. It can replace that sandbox's template
only for a release whose egress and settings the customer's setup approved, so it can roll a new
image without setup: the same power it already has over live containers and functions. On a direct
install this starts once setup runs with this version. On signed installs the verifier accepts only
the signed digest. Egress changes always need the customer's setup.

## Egress on GCP

`internet` on GCP needs a project whose first sandbox did not use Google's default network, and
a stack with an `internet` sandbox cannot also have a sandbox on the default network (`none` or
`allow`): the plan refuses it, because one project runs all its sandboxes on one network.
The plan warns on every GCP sandbox that uses the default network: a project whose first sandbox
used the default network can never run gateway-backed `internet` sandboxes, even after every
sandbox is deleted. To use `internet` later, deploy to a new project. The plan also needs the
gateway image setup installs to serve the gateway's admin protocol, as on Azure; the image this
release pins does. The code path is behind one switch
(`alien_core::gcp_sandbox_gateway::INTERNET_EGRESS_AVAILABLE`), proven by the on-demand live test
(`alien-test`, `gcp_sandbox_internet_live`); set to `false`, the plan refuses a GCP
sandbox declared `internet` at build, release, setup render and deployment.

Deleting a direct-setup deployment with an `internet` sandbox leaves its network attachment, the
attachment's subnet and the VPC in the project: Google does not delete an attachment Agent Platform
has connected to, and setup teardown logs a warning naming it. A new direct-setup deployment with
the same resource prefix adopts them. Every sandbox in a project leaves through the first attachment
that connected, so a deployment with any other prefix cannot run sandboxes in that project; delete
the project to start over.

`internet` sends the sandbox's outbound traffic through the deployment's egress gateway, as on AWS
and Azure, with the same per-sandbox host:port rules and the same `update_egress`. The template is
created with `internetAccess: false`, a network attachment (Private Service Connect interface) and
private ingress, so the only way out of the sandbox is into the deployment's VPC. Setup creates
what that needs, once: the attachment subnet and attachment, the role that lets Agent Platform's
service agent use the attachment (bound before any template, with a wait for it to take effect),
the gateway subnet with its own Cloud NAT, two gateway VMs, and firewall rules that let the
attachment range reach only the gateways' proxy port and deny and log everything else from it.

| Declaration | What the sandbox reaches |
|---|---|
| `internet` | Only what its gateway rules allow, by host and port, changeable live with `update_egress` |
| `none` | Nothing: TCP to public addresses, the metadata server and DNS all fail |

The sandbox has no environment variables from its template. The provider sends the gateway
replicas once over the agent's control channel (the `setEgressProxy` operation) and puts the
proxy variables in each command's environment. Until then the agent has no proxy and a command gets
none. The list must be one to four private IPv4 `ip:port` addresses, and cannot change afterwards.

Limits, stated plainly:
- **Regions.** Agent Platform accepts a network attachment with private ingress only in some
  regions; setup refuses `internet` elsewhere at plan time and never falls back to open outbound.
- **Placement.** A project's first sandbox pins its network placement, and Google cannot change
  it. A project that already ran a sandbox without the deployment network needs a new project for
  `internet`; `none` is unaffected.
- **One path per project.** Sandboxes leave through the project's first connected attachment, and a
  connected attachment cannot be deleted, so removing a deployment leaves that attachment (and its
  subnet and the VPC that holds it) behind.
- **Who can drive these sandboxes.** A template with a network attachment must also have private
  ingress, and its sandboxes have no public host: the public `:execute` call answers 400. Commands
  go through a Private Service Connect endpoint inside the VPC (an internal address and a
  forwarding rule to the tenant's sandbox router). The template controller creates it after the
  template is active, using one short-lived probe sandbox to read the router's service attachment,
  and removes it on teardown. Callers outside the VPC cannot run commands in these sandboxes.
- **One port.** Only one TCP port is measured to cross from the sandbox tenant into the VPC, so
  the gateways answer sandboxes on that port (a setup value) and redirect it to the proxy.
- **Who may connect to the attachment.** The attachment accepts connections automatically
  (`ACCEPT_AUTOMATIC`). Compute Engine can limit an attachment to listed producer projects, but
  the Agent Platform tenant project that connects is Google's, differs per project and is known
  only once it connects, so setup cannot list it in advance. What bounds the attachment instead:
  it exists only in the deployment's VPC, its subnet is reserved for it, and the firewall lets that
  subnet reach only the gateways' proxy port and denies and logs everything else from it.
- **Who may use an `internet` sandbox.** It answers only through the private endpoint, to the
  same edge credential preview uses, so setup creates the signing identity for every `internet`
  sandbox, preview ports or not, and a stack must grant `sandbox/execute` on it to the profile that
  uses it (the plan refuses one that does not).

## Preview on GCP

On Google Cloud, preview access equals command access; port-scoped preview sharing is not
available. Preview is offered as owner access: it succeeds only for a caller that already holds
`sandbox/execute` on the sandbox, and one right gates both. Google's edge JWT is scoped to the
whole sandbox, not to a port, and the same token is accepted on `:execute` and on the agent's own
port, so whoever can mint one can run commands. Alien does not pretend otherwise:
- there is no preview-only identity. The identity that signs the edge JWT may be used only by the
  profiles that hold `sandbox/execute`, and `preview()` asks `:execute` first, with the caller's
  own credentials, so a caller that may not execute gets no header and no signature;
- a declaration that would give preview to someone without execute is refused at plan time;
- the agent's per-port capability stays as a second check on the route. It is not the boundary: a
  holder of the edge JWT can reach the agent's other routes.

Pick another cloud if a preview must be shareable, for example handed to a browser or a third
party. On AWS the preview credential reaches one port and never runs commands.

The Agent Platform sandbox template has no env, args, label, volume or secret field, and a sandbox
carries no metadata the guest can read, so there is no channel to hand the agent a per-deployment
trust root at boot, and egress `none` blocks DNS, so it cannot fetch one. A boundary that lives
inside the sandbox is not available until Google adds such a value.

Egress `none` (`internetAccess: false`) blocks TCP to public addresses, the metadata server and DNS
resolution, measured on the default network placement. The platform has no client token on create,
so a retried create can leave an extra sandbox; `get_or_create` reuses a running sandbox with the
same id.

## Reply limits on GCP

Google Cloud returns at most 2,000,000 bytes for one sandbox call, so on GCP the caller sends a
`replyBudget` and the agent keeps each reply under it:

- A synchronous command (`run_command` with a deadline of 30 seconds or less) returns about 450 KB
  of stdout and 450 KB of stderr; less when the output is many short lines, because each line is
  its own frame. Output past that is dropped, the kept output is a prefix of each stream, and the
  result is marked `truncated`. Use a job for more.
- A job keeps the usual 4 MiB per stream; each poll returns what fits in one reply and the rest on
  the next poll, so the outcome arrives after the last of the output.
- `readFile` accepts `offset` and `length` and returns the file's `totalBytes`. The GCP client
  reads a file in 900 KB pages and joins them, so files keep the agent's 32 MiB limit. An image
  built before paging reads files only up to about 1.1 MB on GCP; rebuild it.

Other clouds send no budget and see no difference.

## Kubernetes: metadata credentials

On Kubernetes the agent runs without capabilities and installs no packet redirect, so a
NetworkPolicy is what shapes a command's network path. Whether the node's metadata address
`169.254.169.254` is reachable depends on the cluster, so the agent does not require it to be
silent. Instead, as the identity that runs commands, it checks that no cloud credentials or
instance identity can be obtained.

The check fails when anything other than a refusal comes back. These count as "nothing
obtainable": no connection (refused, or a dropped connection, which is how a NetworkPolicy
blocks traffic), and an HTTP 401, 403 or 404. Data, a redirect, a 429 or 5xx, an unparseable or
cut-off reply, and a read timeout after the connection opened (the token request included) fail
the check, and the agent log names the cloud and path.

What is asked for:

- `169.254.169.254`, AWS: an IMDSv2 token, then with and without it `iam/security-credentials/`,
  `instance-id`, `user-data`, `iam/info`, the instance's own credentials under
  `identity-credentials/ec2/`, and the signed identity document, `pkcs7` and `signature`.
  A token with no data behind it is fine. The top-level `meta-data/` listing is read as a list:
  only `placement/` and `services/` (what the EKS Auto Mode service serves to a pod) may appear;
  any other entry fails the check.
- `169.254.169.254`, GCP and Azure: the default service account token, the Azure instance
  document and the Azure managed identity token. An Azure 400 "Identity not found" means the
  node has no identity and passes; a 400 asking for a `client_id` means several identities exist
  and fails the check. The GCP instance id is not asked for: GKE Workload Identity serves it to
  every pod and it is not a credential.
- Other addresses that hand out credentials, probed in parallel with the same rule: EKS Pod
  Identity `169.254.170.23:80`, the ECS task credential endpoint `169.254.170.2:80`, the IPv6
  EC2 metadata service `[fd00:ec2::254]:80`, the GKE metadata server `169.254.169.252:988` and
  Azure's wire server `168.63.129.16:80`. Pod Identity answers a request without a token with a
  400; that passes only while the command identity has no token to present. When
  `AWS_CONTAINER_AUTHORIZATION_TOKEN`, the file named by
  `AWS_CONTAINER_AUTHORIZATION_TOKEN_FILE`, the default Pod Identity token file, or a mounted
  service account token is readable, the check presents it, and credentials coming back fail the
  check.

The AWS-shaped requests also reach the metadata services of other clouds. A 400 or 405 reply
that carries `Metadata-Flavor: Google`, or an Azure 400 "Required metadata header not specified",
is read as "this is not an AWS service" for those requests only. It never excuses data: a 2xx
with a body, a redirect or a server error fails whatever the headers say, and every probe is
judged on its own reply. A request that could not be made for a local reason (out of file
descriptors, an unsupported address family) fails the check; only a refused connection, a
timeout and a missing route count as nothing answering. A reply has to start with `HTTP/` and has
to be complete: exactly `Content-Length` bytes of body, a chunked body with its terminating chunk,
or a clean end of stream. A read error, a stall or a short body after the headers fails the check,
for every probe.

This check has been exercised on EKS. GKE and AKS with gateway egress have not been run on a
real cluster yet; their handling is covered by tests that use reply shapes from the providers'
documentation.

The sandbox NetworkPolicy allows and denies by IPv4 range and carries no IPv6 rule, so IPv6
egress is denied by omission; the chart's tests pin that.

The cluster has to keep pod access to node credentials closed: for AWS, IMDSv2 required and hop
limit 1, with no instance profile credentials exposed to pods; for GKE, Workload Identity with no
binding for the sandbox ServiceAccount; for AKS, no node-assigned identity the sandbox must not
use.

`alien-sandbox-agent check-metadata` runs the same check and exits non-zero naming what it found;
run it under the command uid to verify a cluster. The check runs wherever the network is enforced
outside the agent (`ALIEN_SANDBOX_NETWORK_ENFORCER=networkpolicy`); everywhere else (Local, the
AWS guest) nothing may answer on `169.254.169.254` at all, whichever user the agent runs as.
