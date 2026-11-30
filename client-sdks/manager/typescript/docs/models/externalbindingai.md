# ExternalBindingAi

External AI binding: a BYO-key provider (OpenAI/Anthropic, etc.) or a cloud AI service reached with the workload's own identity (Bedrock): A provider reached with a key the installer supplies.

## Example Usage

```typescript
import { ExternalBindingAi } from "@alienplatform/manager-api/models";

let value: ExternalBindingAi = {
  apiKey: "<value>",
  provider: "<value>",
  type: "ai",
};
```

## Fields

| Field                                                                                                                | Type                                                                                                                 | Required                                                                                                             | Description                                                                                                          |
| -------------------------------------------------------------------------------------------------------------------- | -------------------------------------------------------------------------------------------------------------------- | -------------------------------------------------------------------------------------------------------------------- | -------------------------------------------------------------------------------------------------------------------- |
| `apiKey`                                                                                                             | *models.BindingValueStringUnion*                                                                                     | :heavy_check_mark:                                                                                                   | Represents a value that can be either a concrete value, a template expression,<br/>or a reference to a Kubernetes Secret |
| `provider`                                                                                                           | *string*                                                                                                             | :heavy_check_mark:                                                                                                   | The external AI provider name (e.g., "openai", "anthropic")                                                          |
| `type`                                                                                                               | [models.TypeAi2](../models/typeai2.md)                                                                               | :heavy_check_mark:                                                                                                   | N/A                                                                                                                  |
