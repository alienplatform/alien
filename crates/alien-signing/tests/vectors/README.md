# Test vectors

Kept as found. The ACVP files are the `internalProjection.json` of each set with only the test
groups named below kept; every group kept is byte-for-byte its JSON. The other files are whole.

| File | Source | SHA-256 of the source file |
|---|---|---|
| `rfc10073-mldsa65-ecdsa-p256-sha512.json` | RFC 10073 Appendix E, the `id-MLDSA65-ECDSA-P256-SHA512` case with the shared `m` and `ctx`, unwrapped from the RFC text | `f3c1a1e2499eec60c54a6334281b3341307214c41938230a65dbb711dafb43c0` (rfc10073.txt) |
| `acvp-ml-dsa-65-keygen.json` | usnistgov/ACVP-Server `975de31e`, `gen-val/json-files/ML-DSA-keyGen-FIPS204`, group 2 (ML-DSA-65) | `e67ee6540d40e11506c3c4e3b1f79fc1cefcd49820db99fc61f87cc8ba463baf` |
| `acvp-ml-dsa-65-siggen.json` | same commit, `ML-DSA-sigGen-FIPS204`, group 3 (ML-DSA-65, deterministic, external, pure) | `72dcaf5f69853ca267ccd16af9cb40949786aca0fcfbf05d1ebeba132b93af22` |
| `acvp-ml-dsa-65-sigver.json` | same commit, `ML-DSA-sigVer-FIPS204`, group 3 (ML-DSA-65, external, pure) | `47cdd6314c7f746d02421ffcba89d4dbc7bb875ac49e07a029fdfc26fba55437` |
| `acvp-ml-kem-768-encapdecap.json` | same commit, `ML-KEM-encapDecap-FIPS203`, groups 5 (ML-KEM-768 decapsulation) and 10 (ML-KEM-768 encapsulation key check) | `a556952ce869bb89c3a3196a701dad89647c193a34c86eafb61a9d710d5b810f` |
| `mldsa_65_verify_test.json.gz` (gzip, to stay under the repository's 1 MiB file limit; the hash is of the file inside) | C2SP/wycheproof `c0cfeee0`, `testvectors_v1/` | `1ca235f61928421a173a171780beb00264ae9155dc33c52a11e1766cc7979034` |
| `mldsa_65_sign_seed_test.json` | same commit | `e26b2bb9ab8d45ed570ba6828c7e40b6fa3e1545bb8bc2c449c77531760133e0` |
| `ecdsa_secp256r1_sha256_test.json` | same commit | `182db4f3e230f6f9fa9f800d2a614dede30284b8e8438bbfe1171905402e9332` |
