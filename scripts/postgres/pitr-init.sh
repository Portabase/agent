#!/bin/sh
set -eu

psql -v ON_ERROR_STOP=1 --username "$POSTGRES_USER" --dbname postgres <<'SQL'
GRANT EXECUTE ON FUNCTION pg_switch_wal() TO portabase_backup;
SQL
