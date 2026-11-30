# ExternalBindingCloudSQL

External Postgres binding (operator-provided / BYO database): GCP Cloud SQL (host + secret name).

## Example Usage

```typescript
import { ExternalBindingCloudSQL } from "@alienplatform/manager-api/models";

let value: ExternalBindingCloudSQL = {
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

## Fields

| Field                                                                                                                | Type                                                                                                                 | Required                                                                                                             | Description                                                                                                          |
| -------------------------------------------------------------------------------------------------------------------- | -------------------------------------------------------------------------------------------------------------------- | -------------------------------------------------------------------------------------------------------------------- | -------------------------------------------------------------------------------------------------------------------- |
| `database`                                                                                                           | *models.BindingValueStringUnion*                                                                                     | :heavy_check_mark:                                                                                                   | Represents a value that can be either a concrete value, a template expression,<br/>or a reference to a Kubernetes Secret |
| `host`                                                                                                               | *models.BindingValueStringUnion*                                                                                     | :heavy_check_mark:                                                                                                   | Represents a value that can be either a concrete value, a template expression,<br/>or a reference to a Kubernetes Secret |
| `passwordSecretName`                                                                                                 | *models.BindingValueStringUnion*                                                                                     | :heavy_check_mark:                                                                                                   | Represents a value that can be either a concrete value, a template expression,<br/>or a reference to a Kubernetes Secret |
| `port`                                                                                                               | *models.BindingValueU16Union*                                                                                        | :heavy_check_mark:                                                                                                   | Represents a value that can be either a concrete value, a template expression,<br/>or a reference to a Kubernetes Secret |
| `serverCaCertificates`                                                                                               | *models.BindingValueVecStringUnion*                                                                                  | :heavy_check_mark:                                                                                                   | Represents a value that can be either a concrete value, a template expression,<br/>or a reference to a Kubernetes Secret |
| `username`                                                                                                           | *models.BindingValueStringUnion*                                                                                     | :heavy_check_mark:                                                                                                   | Represents a value that can be either a concrete value, a template expression,<br/>or a reference to a Kubernetes Secret |
| `service`                                                                                                            | [models.ServiceCloudSQL](../models/servicecloudsql.md)                                                               | :heavy_check_mark:                                                                                                   | N/A                                                                                                                  |
| `type`                                                                                                               | [models.TypePostgres3](../models/typepostgres3.md)                                                                   | :heavy_check_mark:                                                                                                   | N/A                                                                                                                  |
