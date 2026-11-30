# ExternalBindingServicebus

External queue binding (Kafka, SQS, etc.): Azure Service Bus binding

## Example Usage

```typescript
import { ExternalBindingServicebus } from "@alienplatform/manager-api/models";

let value: ExternalBindingServicebus = {
  namespace: "<value>",
  queueName: "<value>",
  service: "servicebus",
  type: "queue",
};
```

## Fields

| Field                                                                                                                | Type                                                                                                                 | Required                                                                                                             | Description                                                                                                          |
| -------------------------------------------------------------------------------------------------------------------- | -------------------------------------------------------------------------------------------------------------------- | -------------------------------------------------------------------------------------------------------------------- | -------------------------------------------------------------------------------------------------------------------- |
| `namespace`                                                                                                          | *models.BindingValueStringUnion*                                                                                     | :heavy_check_mark:                                                                                                   | Represents a value that can be either a concrete value, a template expression,<br/>or a reference to a Kubernetes Secret |
| `queueName`                                                                                                          | *models.BindingValueStringUnion*                                                                                     | :heavy_check_mark:                                                                                                   | Represents a value that can be either a concrete value, a template expression,<br/>or a reference to a Kubernetes Secret |
| `service`                                                                                                            | [models.ServiceServicebusEnum](../models/serviceservicebusenum.md)                                                   | :heavy_check_mark:                                                                                                   | N/A                                                                                                                  |
| `type`                                                                                                               | [models.TypeQueue3](../models/typequeue3.md)                                                                         | :heavy_check_mark:                                                                                                   | N/A                                                                                                                  |
