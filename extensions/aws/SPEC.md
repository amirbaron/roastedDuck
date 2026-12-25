# aws: DuckDB 2.0.1 contract

Implementation: roastedDuck's compatible implementation.

Upstream: https://github.com/duckdb/duckdb-aws/tree/9ba41b09a0

The pin is what DuckDB publishes for v2.0.1. Its `.github/config/extensions/aws.cmake` has `1b969258`,
which knows no ARNs of Athena. What changed since the pin of DuckDB 1.5.6, the design and
the results of the checks are in `docs/v2.0-extensions.md`; the scripts that make the checks are
described in `scripts/aws-tests/README.md`.

## Surface

- Secrets: the `credential_chain` provider for s3, aws, r2, gcs and rds, with the chain items env,
  config, process, sts, sso, instance, container and web_identity; the provider `none` for all but
  rds; the storage `aws_default`.
- Settings: `aws_default_credentials`, `aws_network_calls_via_duckdb`.
- Functions for S3 buckets, S3 metadata tables, S3 table buckets, CloudFormation stacks and AWS
  system tables, and `duckdb_aws_session_id()`.
- External resource types `aws.s3.bucket`, `aws.cloudformation.stack`, `aws.s3tables.bucket` and
  `aws.system-table`.
- `ATTACH` types `arn`, `rds` and `redshift_postgres`; `redshift` and `athena` only as errors that name
  the extension to install.
- `load_aws_credentials` only as an error that names its replacement.

## Acceptance

aws-sdk-cpp 1.11.820 is the reference for the order of the providers, retries, endpoints and error
names. Its sources are not shipped or compiled into roastedDuck.

Run the upstream SQL tests unchanged on DuckDB 2.0.1 and Rust. Compare the requests of both
engines against a scripted local server, and both against local emulators. Missing services stay
explicit; a skip does not qualify a feature. Never use a real AWS account; live behaviour is
recorded as unverified. No new C/C++ dependencies, binary adapters or default-off gates.
