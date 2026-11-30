# ExternalBinding

Represents a binding to pre-existing infrastructure.

The binding type must match the resource type it's applied to.
Validated at runtime by the executor.


## Supported Types

### `models.ExternalBindingS3`

```typescript
const value: models.ExternalBindingS3 = {
  bucketName: "<value>",
  service: "s3",
  type: "storage",
};
```

### `models.ExternalBindingBlob`

```typescript
const value: models.ExternalBindingBlob = {
  accountName: "<value>",
  containerName: "<value>",
  service: "blob",
  type: "storage",
};
```

### `models.ExternalBindingGcs`

```typescript
const value: models.ExternalBindingGcs = {
  bucketName: "<value>",
  service: "gcs",
  type: "storage",
};
```

### `models.ExternalBindingLocalStorage`

```typescript
const value: models.ExternalBindingLocalStorage = {
  storagePath: "<value>",
  service: "local-storage",
  type: "storage",
};
```

### `models.ExternalBindingSqs`

```typescript
const value: models.ExternalBindingSqs = {
  queueUrl: "https://grandiose-executor.info",
  service: "sqs",
  type: "queue",
};
```

### `models.ExternalBindingPubsub`

```typescript
const value: models.ExternalBindingPubsub = {
  subscription: "<value>",
  topic: "<value>",
  service: "pubsub",
  type: "queue",
};
```

### `models.ExternalBindingServicebus`

```typescript
const value: models.ExternalBindingServicebus = {
  namespace: "<value>",
  queueName: "<value>",
  service: "servicebus",
  type: "queue",
};
```

### `models.ExternalBindingLocalQueue`

```typescript
const value: models.ExternalBindingLocalQueue = {
  queuePath: {
    secretRef: {
      key: "<key>",
      name: "<value>",
    },
  },
  service: "local-queue",
  type: "queue",
};
```

### `models.ExternalBindingLocalQueueHTTP`

```typescript
const value: models.ExternalBindingLocalQueueHTTP = {
  endpoint: "<value>",
  service: "local-queue-http",
  type: "queue",
};
```

### `models.ExternalBindingDynamodb`

```typescript
const value: models.ExternalBindingDynamodb = {
  region: {
    secretRef: {
      key: "<key>",
      name: "<value>",
    },
  },
  tableName: {
    secretRef: {
      key: "<key>",
      name: "<value>",
    },
  },
  service: "dynamodb",
  type: "kv",
};
```

### `models.ExternalBindingFirestore`

```typescript
const value: models.ExternalBindingFirestore = {
  collectionName: "<value>",
  databaseId: "<id>",
  projectId: "<id>",
  service: "firestore",
  type: "kv",
};
```

### `models.ExternalBindingTablestorage`

```typescript
const value: models.ExternalBindingTablestorage = {
  accountName: {
    secretRef: {
      key: "<key>",
      name: "<value>",
    },
  },
  resourceGroupName: "<value>",
  tableName: "<value>",
  service: "tablestorage",
  type: "kv",
};
```

### `models.ExternalBindingRedisKv`

```typescript
const value: models.ExternalBindingRedisKv = {
  connectionUrl: {
    secretRef: {
      key: "<key>",
      name: "<value>",
    },
  },
  service: "redis",
  type: "kv",
};
```

### `models.ExternalBindingLocalKv`

```typescript
const value: models.ExternalBindingLocalKv = {
  dataDir: {
    secretRef: {
      key: "<key>",
      name: "<value>",
    },
  },
  service: "local-kv",
  type: "kv",
};
```

### `models.ExternalBindingEcr`

```typescript
const value: models.ExternalBindingEcr = {
  repositoryPrefix: {
    secretRef: {
      key: "<key>",
      name: "<value>",
    },
  },
  service: "ecr",
  type: "artifact_registry",
};
```

### `models.ExternalBindingAcr`

```typescript
const value: models.ExternalBindingAcr = {
  registryName: "<value>",
  resourceGroupName: "<value>",
  service: "acr",
  type: "artifact_registry",
};
```

### `models.ExternalBindingGar`

```typescript
const value: models.ExternalBindingGar = {
  repositoryName: "<value>",
  service: "gar",
  type: "artifact_registry",
};
```

### `models.ExternalBindingLocal`

```typescript
const value: models.ExternalBindingLocal = {
  dataDir: {
    secretRef: {
      key: "<key>",
      name: "<value>",
    },
  },
  registryUrl: {
    secretRef: {
      key: "<key>",
      name: "<value>",
    },
  },
  service: "local",
  type: "artifact_registry",
};
```

### `models.ExternalBindingParameterStore`

```typescript
const value: models.ExternalBindingParameterStore = {
  vaultPrefix: "<value>",
  service: "parameter-store",
  type: "vault",
};
```

### `models.ExternalBindingSecretManager`

```typescript
const value: models.ExternalBindingSecretManager = {
  vaultPrefix: "<value>",
  service: "secret-manager",
  type: "vault",
};
```

### `models.ExternalBindingKeyVault`

```typescript
const value: models.ExternalBindingKeyVault = {
  vaultName: "<value>",
  service: "key-vault",
  type: "vault",
};
```

### `models.ExternalBindingKubernetesSecret`

```typescript
const value: models.ExternalBindingKubernetesSecret = {
  namespace: "<value>",
  vaultPrefix: "<value>",
  service: "kubernetes-secret",
  type: "vault",
};
```

### `models.ExternalBindingLocalVault`

```typescript
const value: models.ExternalBindingLocalVault = {
  dataDir: "<value>",
  vaultName: "<value>",
  service: "local-vault",
  type: "vault",
};
```

### `models.ExternalBindingContainerAppsEnvironment`

```typescript
const value: models.ExternalBindingContainerAppsEnvironment = {
  defaultDomain: "<value>",
  environmentName: {
    secretRef: {
      key: "<key>",
      name: "<value>",
    },
  },
  resourceGroupName: "<value>",
  resourceId: {
    secretRef: {
      key: "<key>",
      name: "<value>",
    },
  },
  type: "container_apps_environment",
};
```

### `models.ExternalBindingAurora`

```typescript
const value: models.ExternalBindingAurora = {
  clusterEndpoint: {
    secretRef: {
      key: "<key>",
      name: "<value>",
    },
  },
  database: "<value>",
  passwordSecretArn: "<value>",
  port: "<value>",
  username: "Isai.Beatty57",
  service: "aurora",
  type: "postgres",
};
```

### `models.ExternalBindingAuroraManaged`

```typescript
const value: models.ExternalBindingAuroraManaged = {
  clusterEndpoint: {
    secretRef: {
      key: "<key>",
      name: "<value>",
    },
  },
  database: "<value>",
  passwordSecretArn: "<value>",
  port: "<value>",
  username: {
    secretRef: {
      key: "<key>",
      name: "<value>",
    },
  },
  service: "aurora-managed",
  type: "postgres",
};
```

### `models.ExternalBindingCloudSQL`

```typescript
const value: models.ExternalBindingCloudSQL = {
  database: "<value>",
  host: "understated-valuable.name",
  passwordSecretName: "<value>",
  port: 23027,
  serverCaCertificates: "<value>",
  username: {
    secretRef: {
      key: "<key>",
      name: "<value>",
    },
  },
  service: "cloud-sql",
  type: "postgres",
};
```

### `models.ExternalBindingFlexibleServer`

```typescript
const value: models.ExternalBindingFlexibleServer = {
  database: "<value>",
  host: "trusty-peninsula.biz",
  passwordSecretUri: "https://alarmed-unibody.name",
  port: "<value>",
  username: "Shemar_Wehner",
  service: "flexible-server",
  type: "postgres",
};
```

### `models.ExternalBindingExternalPostgres`

```typescript
const value: models.ExternalBindingExternalPostgres = {
  database: {
    secretRef: {
      key: "<key>",
      name: "<value>",
    },
  },
  host: "pink-godparent.name",
  password: {
    secretRef: {
      key: "<key>",
      name: "<value>",
    },
  },
  port: 204073,
  username: {
    secretRef: {
      key: "<key>",
      name: "<value>",
    },
  },
  service: "external",
  type: "postgres",
};
```

### `models.ExternalBindingLocalPostgres`

```typescript
const value: models.ExternalBindingLocalPostgres = {
  database: {
    secretRef: {
      key: "<key>",
      name: "<value>",
    },
  },
  host: "unruly-hubris.info",
  password: "<password>",
  port: {
    secretRef: {
      key: "<key>",
      name: "<value>",
    },
  },
  username: "Arlene.Schuster94",
  service: "local-postgres",
  type: "postgres",
};
```

### `models.ExternalBindingElasticache`

```typescript
const value: models.ExternalBindingElasticache = {
  host: {
    secretRef: {
      key: "<key>",
      name: "<value>",
    },
  },
  passwordSecretArn: "<value>",
  port: 842567,
  username: "Ashley.Barrows64",
  service: "elasticache",
  type: "redis",
};
```

### `models.ExternalBindingMemorystore`

```typescript
const value: models.ExternalBindingMemorystore = {
  host: {
    secretRef: {
      key: "<key>",
      name: "<value>",
    },
  },
  instanceName: "<value>",
  port: "<value>",
  serverCaCertificates: "<value>",
  username: "Edwardo42",
  service: "memorystore",
  type: "redis",
};
```

### `models.ExternalBindingAzureManagedRedis`

```typescript
const value: models.ExternalBindingAzureManagedRedis = {
  databaseResourceId: "<id>",
  host: "questionable-bug.net",
  port: {
    secretRef: {
      key: "<key>",
      name: "<value>",
    },
  },
  username: "Elwyn.Wisozk",
  service: "azure-managed-redis",
  type: "redis",
};
```

### `models.ExternalBindingExternalRedis`

```typescript
const value: models.ExternalBindingExternalRedis = {
  host: "evil-other.info",
  password: {
    secretKeyRef: {
      key: "<key>",
      name: "<value>",
    },
  },
  port: 189392,
  username: "Wilton71",
  service: "external",
  type: "redis",
};
```

### `models.ExternalBindingLocalRedis`

```typescript
const value: models.ExternalBindingLocalRedis = {
  host: {
    secretRef: {
      key: "<key>",
      name: "<value>",
    },
  },
  password: "<password>",
  port: 386556,
  username: {
    secretRef: {
      key: "<key>",
      name: "<value>",
    },
  },
  service: "local-redis",
  type: "redis",
};
```

### `models.ExternalBindingBedrock`

```typescript
const value: models.ExternalBindingBedrock = {
  region: "<value>",
  service: "bedrock",
  type: "ai",
};
```

### `models.ExternalBindingAi`

```typescript
const value: models.ExternalBindingAi = {
  apiKey: "<value>",
  provider: "<value>",
  type: "ai",
};
```

### `models.CustomExternalBinding`

```typescript
const value: models.CustomExternalBinding = {
  service: "<value>",
  type: "<value>",
};
```
