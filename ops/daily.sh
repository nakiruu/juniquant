#!/usr/bin/env bash
# The two sources that serve only their latest file, then the gates they feed (docs/operations.md).
set -euo pipefail
cd /opt/juniquant
set -a; . ./.env; set +a
export QUANT_REGISTRY_PATH=/opt/juniquant/schemas/registry.json LAKE_IO_BIN=/opt/juniquant/target/release/lake-io
exec flock -w 3600 "$QUANT_STATE/locks/jobs.lock" bash -c '
  rc=0
  ./target/release/quant-ingest ishares snapshot || rc=1
  ./target/release/quant-ingest listings archive || rc=1
  ./target/release/quant-ingest gates g1 g5 || rc=1
  exit $rc'
