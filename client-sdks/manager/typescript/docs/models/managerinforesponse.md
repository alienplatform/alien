# ManagerInfoResponse

## Example Usage

```typescript
import { ManagerInfoResponse } from "@alienplatform/manager-api/models";

let value: ManagerInfoResponse = {
  capabilities: {
    charts: true,
    tunnels: true,
  },
  registryHost: "<value>",
  url: "https://gullible-wheel.name/",
  version: "<value>",
};
```

## Fields

| Field                                                                                                                                                | Type                                                                                                                                                 | Required                                                                                                                                             | Description                                                                                                                                          |
| ---------------------------------------------------------------------------------------------------------------------------------------------------- | ---------------------------------------------------------------------------------------------------------------------------------------------------- | ---------------------------------------------------------------------------------------------------------------------------------------------------- | ---------------------------------------------------------------------------------------------------------------------------------------------------- |
| `bundleKeyChain`                                                                                                                                     | [models.SignedStatement](../models/signedstatement.md)[]                                                                                             | :heavy_minus_sign:                                                                                                                                   | The chain of keys that sign air-gapped bundles beside<br/>`bundleSigningKey`, version 1 first. Absent when the manager signs<br/>with the Ed25519 key alone. |
| `bundleSigningKey`                                                                                                                                   | *string*                                                                                                                                             | :heavy_minus_sign:                                                                                                                                   | Public key (`ed25519:<base64>`) that air-gapped environments verify<br/>bundles from this manager with.                                              |
| `capabilities`                                                                                                                                       | [models.ManagerCapabilities](../models/managercapabilities.md)                                                                                       | :heavy_check_mark:                                                                                                                                   | N/A                                                                                                                                                  |
| `operatorImage`                                                                                                                                      | *string*                                                                                                                                             | :heavy_minus_sign:                                                                                                                                   | Operator image the charts this manager serves install.                                                                                               |
| `registryHost`                                                                                                                                       | *string*                                                                                                                                             | :heavy_check_mark:                                                                                                                                   | Registry host (`host[:port]`) release images and charts are pulled from.                                                                             |
| `url`                                                                                                                                                | *string*                                                                                                                                             | :heavy_check_mark:                                                                                                                                   | Public URL deployments and customers use to reach this manager.                                                                                      |
| `version`                                                                                                                                            | *string*                                                                                                                                             | :heavy_check_mark:                                                                                                                                   | Manager version.                                                                                                                                     |
