#!/bin/sh
# The image's shell is toybox's, which takes neither `set -e` nor `if !`, so
# each step says itself what failing means.

rm -f /tmp/dbdelve-seeded

spanner() {
  /google/spanner/bin/spanner "$@" --deployment-endpoint dns:///spanner-omni:15000 \
    --suppress-license-warning
}

until spanner databases list >/dev/null 2>&1; do sleep 2; done

# The server outlived this container: its tables are there already. Omni
# takes tens of seconds over each statement, hence the timeout.
spanner databases describe dbdelve_dev >/dev/null 2>&1 ||
  spanner databases create dbdelve_dev --ddl-file /dbdelve-init/schema.sql --timeout 15m ||
  exit 1

# Upserts on every start, so a seed cut off before them is finished by the next.
spanner sql --database dbdelve_dev --source /dbdelve-init/rows.sql || exit 1

touch /tmp/dbdelve-seeded
while :; do sleep 3600; done
