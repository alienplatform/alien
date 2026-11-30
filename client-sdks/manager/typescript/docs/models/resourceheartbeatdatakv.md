# ResourceHeartbeatDataKv

## Example Usage

```typescript
import { ResourceHeartbeatDataKv } from "@alienplatform/manager-api/models";

let value: ResourceHeartbeatDataKv = {
  data: {
    keySchema: [],
    name: "<value>",
    status: {
      collectionIssues: [
        {
          message: "<value>",
          reason: "not-installed",
          severity: "error",
          source: "<value>",
        },
      ],
      health: "degraded",
      lifecycle: "creating",
      partial: false,
      stale: false,
    },
    backend: "awsDynamoDb",
  },
  resourceType: "kv",
};
```

## Fields

| Field                                                | Type                                                 | Required                                             | Description                                          |
| ---------------------------------------------------- | ---------------------------------------------------- | ---------------------------------------------------- | ---------------------------------------------------- |
| `data`                                               | *models.KvHeartbeatData*                             | :heavy_check_mark:                                   | N/A                                                  |
| `resourceType`                                       | [models.ResourceTypeKv](../models/resourcetypekv.md) | :heavy_check_mark:                                   | N/A                                                  |
