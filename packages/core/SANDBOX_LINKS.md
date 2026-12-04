# Sandbox links

`sandbox.link(service)` lets every sandbox of a Sandbox resource call a service of the same
deployment, such as the app's own API, without that service being public.

```ts
import * as alien from "@alienplatform/core"

const api = new alien.Container("api")
  .code({ type: "image", image: "ghcr.io/example/api:1.0" })
  .port(8080)
  .cpu(1)
  .memory("1Gi")
  .build()

const tools = new alien.Sandbox("tools")
  .code({ type: "image", image: "ghcr.io/example/tools:1.0" })
  .egress("internet")
  .lifecycle({ maxLifetimeSeconds: 3600 })
  .link(api)
  .build()
```

Rust declares the same with `Sandbox::new("tools".into())…link(&api)`.

## What a link does

- A sandbox reaches the linked service through the deployment's egress gateway, the same way
  it reaches the internet: with the sandbox's runtime policy, the gateway's DNS checks, its
  periodic re-checks and its connection log. Only the gateway's last hop differs: it connects
  to the service's internal address inside the deployment's network, never through NAT or the
  internet.
- A link carries any TCP protocol on the service's declared ports: HTTP, WebSocket, and
  database or cache protocols. Through the proxy, use a `CONNECT` tunnel (most clients do for
  WebSocket and other protocols) or a plain-proxy WebSocket request. A plain-proxy WebSocket
  request becomes a WebSocket only when the service answers `101 Switching Protocols` with
  `Upgrade: websocket`; any other answer is passed back with `Connection: close` and the
  connection ends. On AWS, a connection made
  with the proxy turned off for the service's hostname (`NO_PROXY`) still goes through the
  gateway, because the sandbox's agent forwards it. On Kubernetes and locally, use the proxy.
  Other destinations keep the gateway's checks: HTTP must name the destination it goes to, and
  TLS must name it in its server name indication.
- A connection to a linked service can stay open as long as the sandbox: WebSockets and pooled
  database or cache connections can be quiet for minutes. The gateway closes a link connection
  after 30 minutes with no traffic, when the egress token it was opened with expires (at most
  24 hours, never after the sandbox's lifetime), or when a change to the links or the policy no longer
  allows it (within about 30 seconds). It sends TCP keepalives on both sides every minute, so
  load balancers on the path keep quiet connections. Connections to other destinations keep
  the shorter limits: 2 minutes idle and 1 hour in total.
- Only the service's internal hostname reaches it, and only on the service's declared ports.
  Each DNS answer for that name must fall inside the address range the service can have (the
  cluster's Service range, the compute cluster's overlay, or the local deployment network).
  Every other private address stays refused, whatever is linked: other services, the nodes,
  loopback, link-local and cloud metadata addresses.
- Links require `egress("internet")`, and only Containers with a declared port can be linked.
  A link is checked when the stack is planned.
- Links are declared in the stack, reviewed with it, and shown at setup. Sandbox code and
  runtime policies cannot add links.

## Runtime policies narrow links

Links are a ceiling. A sandbox's runtime policy decides which of them a given sandbox uses:

| Policy | Links reachable |
| --- | --- |
| `internet` | every declared link |
| `allow: [..., "link:api"]` | only the links the list names as `link:<resource-id>` |
| `allow: []` | none |

`link:<resource-id>` takes no port; an id the stack does not link matches nothing.

## Bindings

Every command a sandbox runs (`runCommand`, `runInteractive`, `startJob`) receives each linked
service's binding as `ALIEN_<ID>_BINDING`, holding the service's internal URLs only, so code in
the sandbox reads the URL the same way a linked container does. A command whose own `env` sets
one of these names is refused.

The sandbox's own entrypoint, the image process started at create, does not receive them: it
starts before any command and its environment is fixed by the image. Read the binding from a
command, or pass the URL to the sandbox yourself.

The parent reads the same URL with `sandbox.linkUrl("api", 8080)` (Rust:
`Sandbox::link_url`), which answers `null` for a service the sandbox does not link.

Adding a link needs the parent to use an SDK from the release that added links. An older SDK
refuses a linked sandbox's binding on the cloud platforms; locally it ignores the links, so
commands do not receive their bindings.

## Platforms

| Platform | Links | How the gateway reaches the service |
| --- | --- | --- |
| Kubernetes | supported | The Service's cluster name, within the cluster's Service range. The gateway's NetworkPolicy opens only the linked pods and ports. |
| AWS | supported | The container's overlay name `<id>.svc`, within the compute cluster's overlay range. Only the gateway gets a path to the linked container's ports. |
| Local (`alien dev`) | supported | `<id>.svc` on the local deployment network (see below). |
| Google Cloud | supported | The linked container gets an internal passthrough load balancer with a static address in the deployment's workload subnet, and the gateway reaches the service at that one address. A firewall rule admits the gateway's subnet and Google's health checks to the linked ports. |
| Azure | supported | The linked container gets an internal load balancer with a static private address in the deployment's private subnet, and the gateway reaches the service at that one address. |

Planning also refuses links while the deployment installs a gateway image that predates them.
Stacks without links keep the same gateway configuration and the same bindings on every
platform. On Google Cloud, the management role of every container carries the load balancer
permissions a link needs, linked or not, so on an install set up with this version or later the
linked container needs no new permission. On Google Cloud and Azure, setup owns every sandbox and
a link is part of the sandbox's declaration, so a release that adds or removes a link asks for a
setup update first.

### Limits

- One sandbox resource links at most 16 services, and all sandboxes of a deployment together
  link at most 16 distinct services.
- A linked service declares at most 16 ports, and none of them may be port 53: the gateway
  answers DNS itself. Planning refuses other links with the reason.
- A deployment whose Operator predates links does not take a release that declares them (or a
  policy naming `link:<resource-id>`): the release is refused with the Operator version it
  needs, and the deployment keeps its current release.
- On a compute cluster whose control plane predates links, updating the egress gateway with
  links fails until the cluster is updated, instead of running the gateway without them.
- On Google Cloud, a linked container waits until the machines it runs on support internal load
  balancer targets, and its status says so; machines pick that support up when they update.
- On Google Cloud, a linked container's ports are the machine's own ports, so it cannot declare
  ports the machine serves itself (22, 15556 and 17080); the compute cluster refuses the container
  with the reason.

### Removing a link

Removing a link from the stack removes it from the gateway's configuration on the next
heartbeat of the sandbox that publishes that configuration, once the release that removes it is
deployed (on Google Cloud and Azure, after its setup update). The gateway re-reads its
configuration every 60 seconds; from then on it refuses new connections to the service, and its
periodic check closes tunnels already open to it within about 30 seconds. While that sandbox's
refresh or update has failed it publishes nothing, so the removal takes effect once that
sandbox is updated or retried. A gateway that cannot read or apply its configuration keeps the
last one it applied for up to 10 minutes, then refuses all connections.

### Azure

These limits apply on Azure:

- A linked container has exactly one port and no public endpoint: it joins one load balancer
  through one host port. Planning refuses other containers with the reason.
- Adding a link to a running container rolls its replicas onto one shared host port, then
  creates the load balancer.
- Removing the last link stops the gateway from reaching the container as described in
  Removing a link.
  The idle internal load balancer stays until the container is replaced.
- Inside the deployment's own virtual network, the linked container's host port is reachable
  like that of any load-balanced container. Deployments with internet sandboxes refuse
  virtual network peering, and sandboxes reach the container only through the gateway.

### Google Cloud

These limits apply on Google Cloud:

- A linked container has no public endpoint and at most 5 ports: its replicas join one load
  balancer, and the internal load balancer forwards each declared port itself. Planning refuses
  other containers with the reason.
- The load balancer forwards the declared ports unchanged, so one machine runs at most one
  replica of a linked container.
- A protected (signed) deployment refuses links: only its setup creates firewall rules, and a
  link needs one in front of the linked container.
- Removing the last link stops the gateway from reaching the container as described in
  Removing a link.
  The idle internal load balancer and its firewall rule stay until the container is replaced
  or deleted.

### Local development

A local sandbox with links runs behind its own egress gateway container. Each of its sessions
sits alone on its own internal Docker network, which the gateway joins, so the gateway is the
session's only way out: to the internet and to the linked services. A local sandbox without
links keeps today's shared network and has no gateway.

- Each running session of a linked sandbox uses one Docker network, drawn from the daemon's
  address pools. With Docker's default pools that allows about 30 such sessions at once; when
  they run out, creating a session fails with an error naming the `default-address-pools`
  setting of the Docker daemon, which raises the limit.
- A session's gateway token lasts 24 hours. A linked local session that runs longer loses its
  outbound access; create a new session.
- The gateway's signing key exists only in the `alien dev` process. A restart removes every
  session, gateway and session network of the previous run.
- A link added to or removed from the stack reaches running sessions within about 15
  seconds: the gateway container is replaced with the new links, which closes every tunnel
  the old one held, and the running sessions keep their outbound access through the new one.
- Tested on Linux Docker Engine. Docker Desktop on macOS is untested.
