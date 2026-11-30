# CustomHeartbeatData

## Example Usage

```typescript
import { CustomHeartbeatData } from "@alienplatform/manager-api/models";

let value: CustomHeartbeatData = {
  status: {
    collectionIssues: [
      {
        message: "<value>",
        reason: "not-installed",
        severity: "error",
        source: "<value>",
      },
    ],
    health: "unhealthy",
    lifecycle: "deleting",
    partial: false,
    stale: false,
  },
};
```

## Fields

| Field                                                                                                  | Type                                                                                                   | Required                                                                                               | Description                                                                                            |
| ------------------------------------------------------------------------------------------------------ | ------------------------------------------------------------------------------------------------------ | ------------------------------------------------------------------------------------------------------ | ------------------------------------------------------------------------------------------------------ |
| `details`                                                                                              | Record<string, *any*>                                                                                  | :heavy_minus_sign:                                                                                     | Type-specific fields the extension's controller reports, which Alien does not read.                    |
| `status`                                                                                               | [models.CustomHeartbeatStatus](../models/customheartbeatstatus.md)                                     | :heavy_check_mark:                                                                                     | The status fields every heartbeat carries, so a custom heartbeat's health reads like a<br/>built-in one's. |
