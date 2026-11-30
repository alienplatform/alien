# ResourceHeartbeatDataArtifactRegistry

## Example Usage

```typescript
import { ResourceHeartbeatDataArtifactRegistry } from "@alienplatform/manager-api/models";

let value: ResourceHeartbeatDataArtifactRegistry = {
  data: {
    region: "<value>",
    registryId: "<id>",
    registryUri: "https://dead-minor.info/",
    repositories: [],
    repositoriesTruncated: false,
    repositoryCount: 294854,
    repositoryPrefix: "<value>",
    status: {
      collectionIssues: [
        {
          message: "<value>",
          reason: "not-installed",
          severity: "error",
          source: "<value>",
        },
      ],
      health: "healthy",
      lifecycle: "scaling",
      partial: true,
      stale: false,
    },
    backend: "awsEcr",
  },
  resourceType: "artifact-registry",
};
```

## Fields

| Field                                                                            | Type                                                                             | Required                                                                         | Description                                                                      |
| -------------------------------------------------------------------------------- | -------------------------------------------------------------------------------- | -------------------------------------------------------------------------------- | -------------------------------------------------------------------------------- |
| `data`                                                                           | *models.ArtifactRegistryHeartbeatData*                                           | :heavy_check_mark:                                                               | N/A                                                                              |
| `resourceType`                                                                   | [models.ResourceTypeArtifactRegistry](../models/resourcetypeartifactregistry.md) | :heavy_check_mark:                                                               | N/A                                                                              |
