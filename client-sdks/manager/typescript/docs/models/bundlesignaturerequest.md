# BundleSignatureRequest

Body of `POST /v1/deployments/{id}/bundle-signature`.

## Example Usage

```typescript
import { BundleSignatureRequest } from "@alienplatform/manager-api/models";

let value: BundleSignatureRequest = {
  manifest: "<value>",
};
```

## Fields

| Field                                                                                                                                                                                          | Type                                                                                                                                                                                           | Required                                                                                                                                                                                       | Description                                                                                                                                                                                    |
| ---------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------- | ---------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------- | ---------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------- | ---------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------- |
| `format`                                                                                                                                                                                       | *number*                                                                                                                                                                                       | :heavy_minus_sign:                                                                                                                                                                             | 2 to have the manager add its bundle key chain and a signature by its<br/>current key inside the manifest, and return the manifest to package.<br/>Absent: only the Ed25519 signature over `manifest`. |
| `manifest`                                                                                                                                                                                     | *string*                                                                                                                                                                                       | :heavy_check_mark:                                                                                                                                                                             | The bundle's `manifest.json`, base64-encoded, exactly as packaged.                                                                                                                             |
