# ResourceHeartbeatData

The heartbeat of a resource whose type an extension defines.

## Example Usage

```typescript
import { ResourceHeartbeatData } from "@alienplatform/manager-api/models";

let value: ResourceHeartbeatData = {
  data: {
    status: {
      collectionIssues: [],
      health: "unknown",
      lifecycle: "failed",
      partial: false,
      stale: true,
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
