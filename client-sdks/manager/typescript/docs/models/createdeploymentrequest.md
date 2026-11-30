# CreateDeploymentRequest

## Example Usage

```typescript
import { CreateDeploymentRequest } from "@alienplatform/manager-api/models";

let value: CreateDeploymentRequest = {
  name: "<value>",
  platform: "test",
  stackSettings: {
    externalBindings: {
      "key": {
        host: "miserable-metal.org",
        instanceName: "<value>",
        port: {
          secretRef: {
            key: "<key>",
            name: "<value>",
          },
        },
        serverCaCertificates: {
          secretRef: {
            key: "<key>",
            name: "<value>",
          },
        },
        username: "Joesph32",
        service: "memorystore",
        type: "redis",
      },
    },
  },
};
```

## Fields

| Field                                                                                                                              | Type                                                                                                                               | Required                                                                                                                           | Description                                                                                                                        |
| ---------------------------------------------------------------------------------------------------------------------------------- | ---------------------------------------------------------------------------------------------------------------------------------- | ---------------------------------------------------------------------------------------------------------------------------------- | ---------------------------------------------------------------------------------------------------------------------------------- |
| `basePlatform`                                                                                                                     | [models.PlatformEnum](../models/platformenum.md)                                                                                   | :heavy_minus_sign:                                                                                                                 | N/A                                                                                                                                |
| `deploymentGroupId`                                                                                                                | *string*                                                                                                                           | :heavy_minus_sign:                                                                                                                 | N/A                                                                                                                                |
| `environmentVariables`                                                                                                             | [models.EnvironmentVariable](../models/environmentvariable.md)[]                                                                   | :heavy_minus_sign:                                                                                                                 | N/A                                                                                                                                |
| `inputValues`                                                                                                                      | Record<string, *any*>                                                                                                              | :heavy_minus_sign:                                                                                                                 | Stack input values, by input name. Stored with the deployment and read by every<br/>deployment step, like the values a setup collects. |
| `name`                                                                                                                             | *string*                                                                                                                           | :heavy_check_mark:                                                                                                                 | N/A                                                                                                                                |
| `pinnedReleaseId`                                                                                                                  | *string*                                                                                                                           | :heavy_minus_sign:                                                                                                                 | N/A                                                                                                                                |
| `platform`                                                                                                                         | [models.PlatformEnum](../models/platformenum.md)                                                                                   | :heavy_check_mark:                                                                                                                 | Represents the target cloud platform.                                                                                              |
| `resourcePrefix`                                                                                                                   | *string*                                                                                                                           | :heavy_minus_sign:                                                                                                                 | N/A                                                                                                                                |
| `setupHandoff`                                                                                                                     | [models.SetupHandoff](../models/setuphandoff.md)                                                                                   | :heavy_minus_sign:                                                                                                                 | N/A                                                                                                                                |
| `setupMethod`                                                                                                                      | *string*                                                                                                                           | :heavy_minus_sign:                                                                                                                 | N/A                                                                                                                                |
| `stackSettings`                                                                                                                    | [models.StackSettings](../models/stacksettings.md)                                                                                 | :heavy_minus_sign:                                                                                                                 | N/A                                                                                                                                |
