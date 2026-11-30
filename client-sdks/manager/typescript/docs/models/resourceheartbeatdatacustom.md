# ResourceHeartbeatDataCustom

The heartbeat of a resource whose type an extension defines.

## Example Usage

```typescript
import { ResourceHeartbeatDataCustom } from "@alienplatform/manager-api/models";

let value: ResourceHeartbeatDataCustom = {
  data: {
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
  },
  resourceType: "<value>",
};
```

## Fields

| Field                                                                 | Type                                                                  | Required                                                              | Description                                                           |
| --------------------------------------------------------------------- | --------------------------------------------------------------------- | --------------------------------------------------------------------- | --------------------------------------------------------------------- |
| `data`                                                                | [models.CustomHeartbeatData](../models/customheartbeatdata.md)        | :heavy_check_mark:                                                    | N/A                                                                   |
| `resourceType`                                                        | *string*                                                              | :heavy_check_mark:                                                    | The type of a resource an extension defines, such as `acme/dns-zone`. |
