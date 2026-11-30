# @alienplatform/manager-api

Developer-friendly & type-safe Typescript SDK specifically catered to leverage _@alienplatform/manager-api_ API.

[![Built by Speakeasy](https://img.shields.io/badge/Built_by-SPEAKEASY-374151?style=for-the-badge&labelColor=f3f4f6)](https://www.speakeasy.com/?utm_source=@alienplatform/manager-api&utm_campaign=typescript)
[![License: MIT](https://img.shields.io/badge/LICENSE_//_MIT-3b5bdb?style=for-the-badge&labelColor=eff6ff)](https://opensource.org/licenses/MIT)

<br /><br />

> [!IMPORTANT]
> This SDK is not yet ready for production use. To complete setup please follow the steps outlined in your [workspace](https://app.speakeasy.com/org/alien/alien). Delete this section before > publishing to a package manager.

<!-- Start Summary [summary] -->
## Summary

Alien Manager API: Control plane for Alien applications. Manages deployments, releases, commands, and telemetry.
<!-- End Summary [summary] -->

<!-- Start Table of Contents [toc] -->
## Table of Contents
<!-- $toc-max-depth=2 -->
* [@alienplatform/manager-api](#alienplatformmanager-api)
  * [SDK Installation](#sdk-installation)
  * [Requirements](#requirements)
  * [SDK Example Usage](#sdk-example-usage)
  * [Authentication](#authentication)
  * [Available Resources and Operations](#available-resources-and-operations)
  * [Standalone functions](#standalone-functions)
  * [Retries](#retries)
  * [Error Handling](#error-handling)
  * [Custom HTTP Client](#custom-http-client)
  * [Debugging](#debugging)
* [Development](#development)
  * [Maturity](#maturity)
  * [Contributions](#contributions)

<!-- End Table of Contents [toc] -->

<!-- Start SDK Installation [installation] -->
## SDK Installation

> [!TIP]
> To finish publishing your SDK to npm and others you must [run your first generation action](https://www.speakeasy.com/docs/github-setup#step-by-step-guide).


The SDK can be installed with either [npm](https://www.npmjs.com/), [pnpm](https://pnpm.io/), [bun](https://bun.sh/) or [yarn](https://classic.yarnpkg.com/en/) package managers.

### NPM

```bash
npm add <UNSET>
```

### PNPM

```bash
pnpm add <UNSET>
```

### Bun

```bash
bun add <UNSET>
```

### Yarn

```bash
yarn add <UNSET>
```

> [!NOTE]
> This package is published as an ES Module (ESM) only. For applications using
> CommonJS, use `await import()` to import and use this package.
<!-- End SDK Installation [installation] -->

<!-- Start Requirements [requirements] -->
## Requirements

For supported JavaScript runtimes, please consult [RUNTIMES.md](RUNTIMES.md).
<!-- End Requirements [requirements] -->

<!-- Start SDK Example Usage [usage] -->
## SDK Example Usage

### Example

```typescript
import { AlienManager } from "@alienplatform/manager-api";

const alienManager = new AlienManager({
  serverURL: "https://api.example.com",
  bearer: process.env["ALIEN_MANAGER_BEARER"] ?? "",
});

async function run() {
  const result = await alienManager.health.health();

  console.log(result);
}

run();

```
<!-- End SDK Example Usage [usage] -->

<!-- Start Authentication [security] -->
## Authentication

### Per-Client Security Schemes

This SDK supports the following security scheme globally:

| Name     | Type | Scheme      | Environment Variable   |
| -------- | ---- | ----------- | ---------------------- |
| `bearer` | http | HTTP Bearer | `ALIEN_MANAGER_BEARER` |

To authenticate with the API the `bearer` parameter must be set when initializing the SDK client instance. For example:
```typescript
import { AlienManager } from "@alienplatform/manager-api";

const alienManager = new AlienManager({
  serverURL: "https://api.example.com",
  bearer: process.env["ALIEN_MANAGER_BEARER"] ?? "",
});

async function run() {
  const result = await alienManager.health.health();

  console.log(result);
}

run();

```
<!-- End Authentication [security] -->

<!-- Start Available Resources and Operations [operations] -->
## Available Resources and Operations

<details open>
<summary>Available methods</summary>

### [Bindings](docs/sdks/bindings/README.md)

* [resolveBinding](docs/sdks/bindings/README.md#resolvebinding)
* [createSandbox](docs/sdks/bindings/README.md#createsandbox)

### [Commands](docs/sdks/commands/README.md)

* [createCommand](docs/sdks/commands/README.md#createcommand) - Create a new command
* [getCommandStatus](docs/sdks/commands/README.md#getcommandstatus) - Get command status
* [getCommandPayload](docs/sdks/commands/README.md#getcommandpayload) - Get command payload (params and response) from KV
* [storeCommandPayload](docs/sdks/commands/README.md#storecommandpayload) - Store command payload data (params and/or response) directly into KV.
* [submitResponse](docs/sdks/commands/README.md#submitresponse) - Submit response from deployment
* [uploadComplete](docs/sdks/commands/README.md#uploadcomplete) - Mark upload as complete

### [DeploymentGroups](docs/sdks/deploymentgroups/README.md)

* [listDeploymentGroups](docs/sdks/deploymentgroups/README.md#listdeploymentgroups)
* [createDeploymentGroup](docs/sdks/deploymentgroups/README.md#createdeploymentgroup) - Every handler in this file runs `auth::require_auth(&state, &headers)`
and then threads `&subject` into the `DeploymentStore` calls — see the
trait doc on [`DeploymentStore`] for the convention.
* [getDeploymentGroup](docs/sdks/deploymentgroups/README.md#getdeploymentgroup)
* [createDeploymentGroupToken](docs/sdks/deploymentgroups/README.md#createdeploymentgrouptoken)

### [Deployments](docs/sdks/deployments/README.md)

* [listDeployments](docs/sdks/deployments/README.md#listdeployments)
* [createDeployment](docs/sdks/deployments/README.md#createdeployment) - Every handler in this file runs `auth::require_auth(&state, &headers)`
and then threads `&subject` into the `DeploymentStore` calls. Embedders
that proxy to an upstream API can use the subject's `bearer_token` for
passthrough; single-tenant impls ignore it. See the trait doc on
[`DeploymentStore`] for the full convention.
* [getDeployment](docs/sdks/deployments/README.md#getdeployment)
* [signDeploymentBundle](docs/sdks/deployments/README.md#signdeploymentbundle)
* [getDeploymentBundleSources](docs/sdks/deployments/README.md#getdeploymentbundlesources)
* [setDeploymentChannel](docs/sdks/deployments/README.md#setdeploymentchannel)
* [deleteDeployment](docs/sdks/deployments/README.md#deletedeployment)
* [getDeploymentInfo](docs/sdks/deployments/README.md#getdeploymentinfo)
* [getDeploymentLogs](docs/sdks/deployments/README.md#getdeploymentlogs)
* [setDeploymentPin](docs/sdks/deployments/README.md#setdeploymentpin)
* [setQuotaWarningOverrides](docs/sdks/deployments/README.md#setquotawarningoverrides) - Save settings only; retrying a failed deployment remains an explicit operation.
* [redeploy](docs/sdks/deployments/README.md#redeploy)
* [retryDeployment](docs/sdks/deployments/README.md#retrydeployment)
* [getDeploymentRouting](docs/sdks/deployments/README.md#getdeploymentrouting)
* [importDeploymentStatus](docs/sdks/deployments/README.md#importdeploymentstatus)
* [getDeploymentTarget](docs/sdks/deployments/README.md#getdeploymenttarget)

### [Health](docs/sdks/health/README.md)

* [health](docs/sdks/health/README.md#health)

### [Identity](docs/sdks/identity/README.md)

* [issueEnrollmentCode](docs/sdks/identity/README.md#issueenrollmentcode) - Issue the code that `management.enrollmentCode` carries into a Helm install.
* [issueSetupCredential](docs/sdks/identity/README.md#issuesetupcredential) - Issue a short-lived key for rerunning an installation, to its own Operator.
* [enrollRuntimeIdentity](docs/sdks/identity/README.md#enrollruntimeidentity)
* [exchangeRuntimeIdentity](docs/sdks/identity/README.md#exchangeruntimeidentity) - Exchange a verified component proof for one bounded runtime purpose.
* [rotateRuntimeIdentity](docs/sdks/identity/README.md#rotateruntimeidentity)

### [Leases](docs/sdks/leases/README.md)

* [acquireLeases](docs/sdks/leases/README.md#acquireleases) - Acquire leases for polling deployments
* [releaseLease](docs/sdks/leases/README.md#releaselease) - Release a lease

### [Manager](docs/sdks/manager/README.md)

* [managerInfo](docs/sdks/manager/README.md#managerinfo)

### [Releases](docs/sdks/releases/README.md)

* [listManagerReleaseChannels](docs/sdks/releases/README.md#listmanagerreleasechannels)
* [createManagerReleaseChannel](docs/sdks/releases/README.md#createmanagerreleasechannel)
* [deleteManagerReleaseChannel](docs/sdks/releases/README.md#deletemanagerreleasechannel)
* [listReleases](docs/sdks/releases/README.md#listreleases) - `GET /v1/releases` — Inbound: workspace / project bearer (or authenticated
user). Outbound: caller bearer (passthrough). Returns only releases the
caller may read.
* [createRelease](docs/sdks/releases/README.md#createrelease)
* [getLatestRelease](docs/sdks/releases/README.md#getlatestrelease)
* [getRelease](docs/sdks/releases/README.md#getrelease)
* [promoteManagerRelease](docs/sdks/releases/README.md#promotemanagerrelease)

### [Signing](docs/sdks/signing/README.md)

* [listConfigStatements](docs/sdks/signing/README.md#listconfigstatements)
* [addConfigStatement](docs/sdks/signing/README.md#addconfigstatement)
* [getPendingChange](docs/sdks/signing/README.md#getpendingchange)
* [resolvePendingChange](docs/sdks/signing/README.md#resolvependingchange)
* [listPendingChanges](docs/sdks/signing/README.md#listpendingchanges)
* [createPendingChange](docs/sdks/signing/README.md#creatependingchange)
* [listSignerLists](docs/sdks/signing/README.md#listsignerlists)
* [addSignerList](docs/sdks/signing/README.md#addsignerlist)
* [getProjectSigning](docs/sdks/signing/README.md#getprojectsigning)

### [StackImport](docs/sdks/stackimport/README.md)

* [stackImport](docs/sdks/stackimport/README.md#stackimport) - `POST /v1/stack/import` — Inbound: deployment-group bearer.

### [Sync](docs/sdks/sync/README.md)

* [initialize](docs/sdks/sync/README.md#initialize) - `POST /v1/initialize` — Inbound: deployment-group bearer (typical),
or workspace bearer for self-hosted operator workflows. New deployments
are created via `DeploymentStore::create_deployment(caller, …)` so
embedders that proxy to an upstream API write the row in the dg's
workspace, not the manager's.
* [agentSync](docs/sdks/sync/README.md#agentsync) - `POST /v1/sync` — Inbound: deployment bearer. The agent-driven sync
path; `caller: &Subject` is threaded into the store so embedders see
the agent's own scope.
* [acquire](docs/sdks/sync/README.md#acquire) - `POST /v1/sync/acquire` — Inbound: workspace / dg / deployment bearer.
`caller: &Subject` is threaded into `DeploymentStore::acquire` so
embedders can authorize against the inbound caller's scope.
* [reconcile](docs/sdks/sync/README.md#reconcile) - `POST /v1/sync/reconcile` — Inbound: workspace / dg / deployment
bearer. `caller: &Subject` is threaded into `DeploymentStore::reconcile`.
* [release](docs/sdks/sync/README.md#release) - `POST /v1/sync/release` — Inbound: workspace / dg / deployment bearer.
`caller: &Subject` is threaded into `DeploymentStore::release`.
* [renew](docs/sdks/sync/README.md#renew) - Renew an acquired deployment lease without writing deployment state.

### [Tokens](docs/sdks/tokens/README.md)

* [listTokens](docs/sdks/tokens/README.md#listtokens)
* [deleteToken](docs/sdks/tokens/README.md#deletetoken)

### [Values](docs/sdks/values/README.md)

* [listValues](docs/sdks/values/README.md#listvalues)
* [putValues](docs/sdks/values/README.md#putvalues) - Stores the values, replacing any held in the same slots. With the header `If-None-Match: *` the request must carry exactly one value, and it is written only when its slot is empty, atomically: of several concurrent conditional writes to one slot exactly one succeeds. A manager that serves values (`capabilities.values` = 1) honours this header.
* [deleteScope](docs/sdks/values/README.md#deletescope) - Removes every value of a setup link or registration scope, for when the link is revoked or the registration expires. A deployment scope is refused: its values go with the deployment.
* [exportValues](docs/sdks/values/README.md#exportvalues) - Sends the stored values of the named slots to another manager, which writes them with the token given. The values go from this manager to the target; the response carries only the target's metadata. The caller's token must be an export token naming the target URL, and the request may name no other.
* [moveValues](docs/sdks/values/README.md#movevalues) - Copies a setup link's values, or moves a registration's values, into the deployment created from it. Needs a signed claim that names the source and the deployment; nothing in the request body or path chooses the destination. Repeating a finished move changes nothing.
* [verifyValues](docs/sdks/values/README.md#verifyvalues)
* [deleteValue](docs/sdks/values/README.md#deletevalue)

### [Vault](docs/sdks/vault/README.md)

* [getSecret](docs/sdks/vault/README.md#getsecret)
* [setSecret](docs/sdks/vault/README.md#setsecret)
* [deleteSecret](docs/sdks/vault/README.md#deletesecret)

### [Whoami](docs/sdks/whoami/README.md)

* [whoami](docs/sdks/whoami/README.md#whoami)

</details>
<!-- End Available Resources and Operations [operations] -->

<!-- Start Standalone functions [standalone-funcs] -->
## Standalone functions

All the methods listed above are available as standalone functions. These
functions are ideal for use in applications running in the browser, serverless
runtimes or other environments where application bundle size is a primary
concern. When using a bundler to build your application, all unused
functionality will be either excluded from the final bundle or tree-shaken away.

To read more about standalone functions, check [FUNCTIONS.md](./FUNCTIONS.md).

<details>

<summary>Available standalone functions</summary>

- [`bindingsCreateSandbox`](docs/sdks/bindings/README.md#createsandbox)
- [`bindingsResolveBinding`](docs/sdks/bindings/README.md#resolvebinding)
- [`commandsCreateCommand`](docs/sdks/commands/README.md#createcommand) - Create a new command
- [`commandsGetCommandPayload`](docs/sdks/commands/README.md#getcommandpayload) - Get command payload (params and response) from KV
- [`commandsGetCommandStatus`](docs/sdks/commands/README.md#getcommandstatus) - Get command status
- [`commandsStoreCommandPayload`](docs/sdks/commands/README.md#storecommandpayload) - Store command payload data (params and/or response) directly into KV.
- [`commandsSubmitResponse`](docs/sdks/commands/README.md#submitresponse) - Submit response from deployment
- [`commandsUploadComplete`](docs/sdks/commands/README.md#uploadcomplete) - Mark upload as complete
- [`deploymentGroupsCreateDeploymentGroup`](docs/sdks/deploymentgroups/README.md#createdeploymentgroup) - Every handler in this file runs `auth::require_auth(&state, &headers)`
and then threads `&subject` into the `DeploymentStore` calls — see the
trait doc on [`DeploymentStore`] for the convention.
- [`deploymentGroupsCreateDeploymentGroupToken`](docs/sdks/deploymentgroups/README.md#createdeploymentgrouptoken)
- [`deploymentGroupsGetDeploymentGroup`](docs/sdks/deploymentgroups/README.md#getdeploymentgroup)
- [`deploymentGroupsListDeploymentGroups`](docs/sdks/deploymentgroups/README.md#listdeploymentgroups)
- [`deploymentsCreateDeployment`](docs/sdks/deployments/README.md#createdeployment) - Every handler in this file runs `auth::require_auth(&state, &headers)`
and then threads `&subject` into the `DeploymentStore` calls. Embedders
that proxy to an upstream API can use the subject's `bearer_token` for
passthrough; single-tenant impls ignore it. See the trait doc on
[`DeploymentStore`] for the full convention.
- [`deploymentsDeleteDeployment`](docs/sdks/deployments/README.md#deletedeployment)
- [`deploymentsGetDeployment`](docs/sdks/deployments/README.md#getdeployment)
- [`deploymentsGetDeploymentBundleSources`](docs/sdks/deployments/README.md#getdeploymentbundlesources)
- [`deploymentsGetDeploymentInfo`](docs/sdks/deployments/README.md#getdeploymentinfo)
- [`deploymentsGetDeploymentLogs`](docs/sdks/deployments/README.md#getdeploymentlogs)
- [`deploymentsGetDeploymentRouting`](docs/sdks/deployments/README.md#getdeploymentrouting)
- [`deploymentsGetDeploymentTarget`](docs/sdks/deployments/README.md#getdeploymenttarget)
- [`deploymentsImportDeploymentStatus`](docs/sdks/deployments/README.md#importdeploymentstatus)
- [`deploymentsListDeployments`](docs/sdks/deployments/README.md#listdeployments)
- [`deploymentsRedeploy`](docs/sdks/deployments/README.md#redeploy)
- [`deploymentsRetryDeployment`](docs/sdks/deployments/README.md#retrydeployment)
- [`deploymentsSetDeploymentChannel`](docs/sdks/deployments/README.md#setdeploymentchannel)
- [`deploymentsSetDeploymentPin`](docs/sdks/deployments/README.md#setdeploymentpin)
- [`deploymentsSetQuotaWarningOverrides`](docs/sdks/deployments/README.md#setquotawarningoverrides) - Save settings only; retrying a failed deployment remains an explicit operation.
- [`deploymentsSignDeploymentBundle`](docs/sdks/deployments/README.md#signdeploymentbundle)
- [`healthHealth`](docs/sdks/health/README.md#health)
- [`identityEnrollRuntimeIdentity`](docs/sdks/identity/README.md#enrollruntimeidentity)
- [`identityExchangeRuntimeIdentity`](docs/sdks/identity/README.md#exchangeruntimeidentity) - Exchange a verified component proof for one bounded runtime purpose.
- [`identityIssueEnrollmentCode`](docs/sdks/identity/README.md#issueenrollmentcode) - Issue the code that `management.enrollmentCode` carries into a Helm install.
- [`identityIssueSetupCredential`](docs/sdks/identity/README.md#issuesetupcredential) - Issue a short-lived key for rerunning an installation, to its own Operator.
- [`identityRotateRuntimeIdentity`](docs/sdks/identity/README.md#rotateruntimeidentity)
- [`leasesAcquireLeases`](docs/sdks/leases/README.md#acquireleases) - Acquire leases for polling deployments
- [`leasesReleaseLease`](docs/sdks/leases/README.md#releaselease) - Release a lease
- [`managerManagerInfo`](docs/sdks/manager/README.md#managerinfo)
- [`releasesCreateManagerReleaseChannel`](docs/sdks/releases/README.md#createmanagerreleasechannel)
- [`releasesCreateRelease`](docs/sdks/releases/README.md#createrelease)
- [`releasesDeleteManagerReleaseChannel`](docs/sdks/releases/README.md#deletemanagerreleasechannel)
- [`releasesGetLatestRelease`](docs/sdks/releases/README.md#getlatestrelease)
- [`releasesGetRelease`](docs/sdks/releases/README.md#getrelease)
- [`releasesListManagerReleaseChannels`](docs/sdks/releases/README.md#listmanagerreleasechannels)
- [`releasesListReleases`](docs/sdks/releases/README.md#listreleases) - `GET /v1/releases` — Inbound: workspace / project bearer (or authenticated
user). Outbound: caller bearer (passthrough). Returns only releases the
caller may read.
- [`releasesPromoteManagerRelease`](docs/sdks/releases/README.md#promotemanagerrelease)
- [`signingAddConfigStatement`](docs/sdks/signing/README.md#addconfigstatement)
- [`signingAddSignerList`](docs/sdks/signing/README.md#addsignerlist)
- [`signingCreatePendingChange`](docs/sdks/signing/README.md#creatependingchange)
- [`signingGetPendingChange`](docs/sdks/signing/README.md#getpendingchange)
- [`signingGetProjectSigning`](docs/sdks/signing/README.md#getprojectsigning)
- [`signingListConfigStatements`](docs/sdks/signing/README.md#listconfigstatements)
- [`signingListPendingChanges`](docs/sdks/signing/README.md#listpendingchanges)
- [`signingListSignerLists`](docs/sdks/signing/README.md#listsignerlists)
- [`signingResolvePendingChange`](docs/sdks/signing/README.md#resolvependingchange)
- [`stackImportStackImport`](docs/sdks/stackimport/README.md#stackimport) - `POST /v1/stack/import` — Inbound: deployment-group bearer.
- [`syncAcquire`](docs/sdks/sync/README.md#acquire) - `POST /v1/sync/acquire` — Inbound: workspace / dg / deployment bearer.
`caller: &Subject` is threaded into `DeploymentStore::acquire` so
embedders can authorize against the inbound caller's scope.
- [`syncAgentSync`](docs/sdks/sync/README.md#agentsync) - `POST /v1/sync` — Inbound: deployment bearer. The agent-driven sync
path; `caller: &Subject` is threaded into the store so embedders see
the agent's own scope.
- [`syncInitialize`](docs/sdks/sync/README.md#initialize) - `POST /v1/initialize` — Inbound: deployment-group bearer (typical),
or workspace bearer for self-hosted operator workflows. New deployments
are created via `DeploymentStore::create_deployment(caller, …)` so
embedders that proxy to an upstream API write the row in the dg's
workspace, not the manager's.
- [`syncReconcile`](docs/sdks/sync/README.md#reconcile) - `POST /v1/sync/reconcile` — Inbound: workspace / dg / deployment
bearer. `caller: &Subject` is threaded into `DeploymentStore::reconcile`.
- [`syncRelease`](docs/sdks/sync/README.md#release) - `POST /v1/sync/release` — Inbound: workspace / dg / deployment bearer.
`caller: &Subject` is threaded into `DeploymentStore::release`.
- [`syncRenew`](docs/sdks/sync/README.md#renew) - Renew an acquired deployment lease without writing deployment state.
- [`tokensDeleteToken`](docs/sdks/tokens/README.md#deletetoken)
- [`tokensListTokens`](docs/sdks/tokens/README.md#listtokens)
- [`valuesDeleteScope`](docs/sdks/values/README.md#deletescope) - Removes every value of a setup link or registration scope, for when the link is revoked or the registration expires. A deployment scope is refused: its values go with the deployment.
- [`valuesDeleteValue`](docs/sdks/values/README.md#deletevalue)
- [`valuesExportValues`](docs/sdks/values/README.md#exportvalues) - Sends the stored values of the named slots to another manager, which writes them with the token given. The values go from this manager to the target; the response carries only the target's metadata. The caller's token must be an export token naming the target URL, and the request may name no other.
- [`valuesListValues`](docs/sdks/values/README.md#listvalues)
- [`valuesMoveValues`](docs/sdks/values/README.md#movevalues) - Copies a setup link's values, or moves a registration's values, into the deployment created from it. Needs a signed claim that names the source and the deployment; nothing in the request body or path chooses the destination. Repeating a finished move changes nothing.
- [`valuesPutValues`](docs/sdks/values/README.md#putvalues) - Stores the values, replacing any held in the same slots. With the header `If-None-Match: *` the request must carry exactly one value, and it is written only when its slot is empty, atomically: of several concurrent conditional writes to one slot exactly one succeeds. A manager that serves values (`capabilities.values` = 1) honours this header.
- [`valuesVerifyValues`](docs/sdks/values/README.md#verifyvalues)
- [`vaultDeleteSecret`](docs/sdks/vault/README.md#deletesecret)
- [`vaultGetSecret`](docs/sdks/vault/README.md#getsecret)
- [`vaultSetSecret`](docs/sdks/vault/README.md#setsecret)
- [`whoamiWhoami`](docs/sdks/whoami/README.md#whoami)

</details>
<!-- End Standalone functions [standalone-funcs] -->

<!-- Start Retries [retries] -->
## Retries

Some of the endpoints in this SDK support retries.  If you use the SDK without any configuration, it will fall back to the default retry strategy provided by the API.  However, the default retry strategy can be overridden on a per-operation basis, or across the entire SDK.

To change the default retry strategy for a single API call, simply provide a retryConfig object to the call:
```typescript
import { AlienManager } from "@alienplatform/manager-api";

const alienManager = new AlienManager({
  serverURL: "https://api.example.com",
  bearer: process.env["ALIEN_MANAGER_BEARER"] ?? "",
});

async function run() {
  const result = await alienManager.health.health({
    retries: {
      strategy: "backoff",
      backoff: {
        initialInterval: 1,
        maxInterval: 50,
        exponent: 1.1,
        maxElapsedTime: 100,
      },
      retryConnectionErrors: false,
    },
  });

  console.log(result);
}

run();

```

If you'd like to override the default retry strategy for all operations that support retries, you can provide a retryConfig at SDK initialization:
```typescript
import { AlienManager } from "@alienplatform/manager-api";

const alienManager = new AlienManager({
  serverURL: "https://api.example.com",
  retryConfig: {
    strategy: "backoff",
    backoff: {
      initialInterval: 1,
      maxInterval: 50,
      exponent: 1.1,
      maxElapsedTime: 100,
    },
    retryConnectionErrors: false,
  },
  bearer: process.env["ALIEN_MANAGER_BEARER"] ?? "",
});

async function run() {
  const result = await alienManager.health.health();

  console.log(result);
}

run();

```
<!-- End Retries [retries] -->

<!-- Start Error Handling [errors] -->
## Error Handling

[`AlienManagerError`](./src/models/errors/alienmanagererror.ts) is the base class for all HTTP error responses. It has the following properties:

| Property            | Type       | Description                                                                             |
| ------------------- | ---------- | --------------------------------------------------------------------------------------- |
| `error.message`     | `string`   | Error message                                                                           |
| `error.statusCode`  | `number`   | HTTP response status code eg `404`                                                      |
| `error.headers`     | `Headers`  | HTTP response headers                                                                   |
| `error.body`        | `string`   | HTTP body. Can be empty string if no body is returned.                                  |
| `error.rawResponse` | `Response` | Raw HTTP response                                                                       |
| `error.data$`       |            | Optional. Some errors may contain structured data. [See Error Classes](#error-classes). |

### Example
```typescript
import { AlienManager } from "@alienplatform/manager-api";
import * as errors from "@alienplatform/manager-api/models/errors";

const alienManager = new AlienManager({
  serverURL: "https://api.example.com",
  bearer: process.env["ALIEN_MANAGER_BEARER"] ?? "",
});

async function run() {
  try {
    const result = await alienManager.bindings.resolveBinding({
      deploymentId: "<id>",
    });

    console.log(result);
  } catch (error) {
    // The base class for HTTP error responses
    if (error instanceof errors.AlienManagerError) {
      console.log(error.message);
      console.log(error.statusCode);
      console.log(error.body);
      console.log(error.headers);

      // Depending on the method different errors may be thrown
      if (error instanceof errors.AlienError) {
        console.log(error.data$.code); // string
        console.log(error.data$.context); // any
        console.log(error.data$.hint); // string
        console.log(error.data$.httpStatusCode); // number
        console.log(error.data$.internal); // boolean
      }
    }
  }
}

run();

```

### Error Classes
**Primary error:**
* [`AlienManagerError`](./src/models/errors/alienmanagererror.ts): The base class for HTTP error responses.

<details><summary>Less common errors (8)</summary>

<br />

**Network errors:**
* [`ConnectionError`](./src/models/errors/httpclienterrors.ts): HTTP client was unable to make a request to a server.
* [`RequestTimeoutError`](./src/models/errors/httpclienterrors.ts): HTTP request timed out due to an AbortSignal signal.
* [`RequestAbortedError`](./src/models/errors/httpclienterrors.ts): HTTP request was aborted by the client.
* [`InvalidRequestError`](./src/models/errors/httpclienterrors.ts): Any input used to create a request is invalid.
* [`UnexpectedClientError`](./src/models/errors/httpclienterrors.ts): Unrecognised or unexpected error.


**Inherit from [`AlienManagerError`](./src/models/errors/alienmanagererror.ts)**:
* [`ErrorResponse`](./src/models/errors/errorresponse.ts): Error response wrapper for API endpoints. Applicable to 8 of 74 methods.*
* [`AlienError`](./src/models/errors/alienerror.ts): Canonical error container that provides a structured way to represent errors with rich metadata including error codes, human-readable messages, context, and chaining capabilities for error propagation.  This struct is designed to be both machine-readable and user-friendly, supporting serialization for API responses and detailed error reporting in distributed systems. Applicable to 3 of 74 methods.*
* [`ResponseValidationError`](./src/models/errors/responsevalidationerror.ts): Type mismatch between the data returned from the server and the structure expected by the SDK. See `error.rawValue` for the raw value and `error.pretty()` for a nicely formatted multi-line string.

</details>

\* Check [the method documentation](#available-resources-and-operations) to see if the error is applicable.
<!-- End Error Handling [errors] -->

<!-- Start Custom HTTP Client [http-client] -->
## Custom HTTP Client

The TypeScript SDK makes API calls using an `HTTPClient` that wraps the native
[Fetch API](https://developer.mozilla.org/en-US/docs/Web/API/Fetch_API). This
client is a thin wrapper around `fetch` and provides the ability to attach hooks
around the request lifecycle that can be used to modify the request or handle
errors and response.

The `HTTPClient` constructor takes an optional `fetcher` argument that can be
used to integrate a third-party HTTP client or when writing tests to mock out
the HTTP client and feed in fixtures.

The following example shows how to use the `"beforeRequest"` hook to to add a
custom header and a timeout to requests and how to use the `"requestError"` hook
to log errors:

```typescript
import { AlienManager } from "@alienplatform/manager-api";
import { HTTPClient } from "@alienplatform/manager-api/lib/http";

const httpClient = new HTTPClient({
  // fetcher takes a function that has the same signature as native `fetch`.
  fetcher: (request) => {
    return fetch(request);
  }
});

httpClient.addHook("beforeRequest", (request) => {
  const nextRequest = new Request(request, {
    signal: request.signal || AbortSignal.timeout(5000)
  });

  nextRequest.headers.set("x-custom-header", "custom value");

  return nextRequest;
});

httpClient.addHook("requestError", (error, request) => {
  console.group("Request Error");
  console.log("Reason:", `${error}`);
  console.log("Endpoint:", `${request.method} ${request.url}`);
  console.groupEnd();
});

const sdk = new AlienManager({ httpClient: httpClient });
```
<!-- End Custom HTTP Client [http-client] -->

<!-- Start Debugging [debug] -->
## Debugging

You can setup your SDK to emit debug logs for SDK requests and responses.

You can pass a logger that matches `console`'s interface as an SDK option.

> [!WARNING]
> Beware that debug logging will reveal secrets, like API tokens in headers, in log messages printed to a console or files. It's recommended to use this feature only during local development and not in production.

```typescript
import { AlienManager } from "@alienplatform/manager-api";

const sdk = new AlienManager({ debugLogger: console });
```

You can also enable a default debug logger by setting an environment variable `ALIEN_MANAGER_DEBUG` to true.
<!-- End Debugging [debug] -->

<!-- Placeholder for Future Speakeasy SDK Sections -->

# Development

## Maturity

This SDK is in beta, and there may be breaking changes between versions without a major version update. Therefore, we recommend pinning usage
to a specific package version. This way, you can install the same version each time without breaking changes unless you are intentionally
looking for the latest version.

## Contributions

While we value open-source contributions to this SDK, this library is generated programmatically. Any manual changes added to internal files will be overwritten on the next generation.
We look forward to hearing your feedback. Feel free to open a PR or an issue with a proof of concept and we'll do our best to include it in a future release.

### SDK Created by [Speakeasy](https://www.speakeasy.com/?utm_source=@alienplatform/manager-api&utm_campaign=typescript)
