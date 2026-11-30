# ExternalBindingSqs

External queue binding (Kafka, SQS, etc.): AWS SQS binding

## Example Usage

```typescript
import { ExternalBindingSqs } from "@alienplatform/manager-api/models";

let value: ExternalBindingSqs = {
  queueUrl: "https://grandiose-executor.info",
  service: "sqs",
  type: "queue",
};
```

## Fields

| Field                                                                                                                | Type                                                                                                                 | Required                                                                                                             | Description                                                                                                          |
| -------------------------------------------------------------------------------------------------------------------- | -------------------------------------------------------------------------------------------------------------------- | -------------------------------------------------------------------------------------------------------------------- | -------------------------------------------------------------------------------------------------------------------- |
| `queueUrl`                                                                                                           | *models.BindingValueStringUnion*                                                                                     | :heavy_check_mark:                                                                                                   | Represents a value that can be either a concrete value, a template expression,<br/>or a reference to a Kubernetes Secret |
| `service`                                                                                                            | [models.ServiceSqsEnum](../models/servicesqsenum.md)                                                                 | :heavy_check_mark:                                                                                                   | N/A                                                                                                                  |
| `type`                                                                                                               | [models.TypeQueue1](../models/typequeue1.md)                                                                         | :heavy_check_mark:                                                                                                   | N/A                                                                                                                  |
