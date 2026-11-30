# ExternalBindingLocalPostgres

External Postgres binding (operator-provided / BYO database): Local embedded Postgres process.

## Example Usage

```typescript
import { ExternalBindingLocalPostgres } from "@alienplatform/manager-api/models";

let value: ExternalBindingLocalPostgres = {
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

## Fields

| Field                                                                                                                | Type                                                                                                                 | Required                                                                                                             | Description                                                                                                          | Example                                                                                                              |
| -------------------------------------------------------------------------------------------------------------------- | -------------------------------------------------------------------------------------------------------------------- | -------------------------------------------------------------------------------------------------------------------- | -------------------------------------------------------------------------------------------------------------------- | -------------------------------------------------------------------------------------------------------------------- |
| `database`                                                                                                           | *models.BindingValueStringUnion*                                                                                     | :heavy_check_mark:                                                                                                   | Represents a value that can be either a concrete value, a template expression,<br/>or a reference to a Kubernetes Secret |                                                                                                                      |
| `host`                                                                                                               | *models.BindingValueStringUnion*                                                                                     | :heavy_check_mark:                                                                                                   | Represents a value that can be either a concrete value, a template expression,<br/>or a reference to a Kubernetes Secret |                                                                                                                      |
| `password`                                                                                                           | *string*                                                                                                             | :heavy_check_mark:                                                                                                   | N/A                                                                                                                  | <password>                                                                                                           |
| `port`                                                                                                               | *models.BindingValueU16Union*                                                                                        | :heavy_check_mark:                                                                                                   | Represents a value that can be either a concrete value, a template expression,<br/>or a reference to a Kubernetes Secret |                                                                                                                      |
| `username`                                                                                                           | *models.BindingValueStringUnion*                                                                                     | :heavy_check_mark:                                                                                                   | Represents a value that can be either a concrete value, a template expression,<br/>or a reference to a Kubernetes Secret |                                                                                                                      |
| `service`                                                                                                            | [models.ServiceLocalPostgres](../models/servicelocalpostgres.md)                                                     | :heavy_check_mark:                                                                                                   | N/A                                                                                                                  |                                                                                                                      |
| `type`                                                                                                               | [models.TypePostgres6](../models/typepostgres6.md)                                                                   | :heavy_check_mark:                                                                                                   | N/A                                                                                                                  |                                                                                                                      |
