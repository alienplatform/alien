# Signature

One signature over a statement's payload.

## Example Usage

```typescript
import { Signature } from "@alienplatform/manager-api/models";

let value: Signature = {
  sig: "<value>",
  signer: "<value>",
};
```

## Fields

| Field                                                                                                                          | Type                                                                                                                           | Required                                                                                                                       | Description                                                                                                                    |
| ------------------------------------------------------------------------------------------------------------------------------ | ------------------------------------------------------------------------------------------------------------------------------ | ------------------------------------------------------------------------------------------------------------------------------ | ------------------------------------------------------------------------------------------------------------------------------ |
| `sig`                                                                                                                          | *string*                                                                                                                       | :heavy_check_mark:                                                                                                             | Signature over the payload bytes: base64 DER ECDSA for an `ecdsa-p256`<br/>signer, `<algorithm>:<base64>` for any other algorithm. |
| `signer`                                                                                                                       | *string*                                                                                                                       | :heavy_check_mark:                                                                                                             | Id of the signer on the signer list.                                                                                           |
