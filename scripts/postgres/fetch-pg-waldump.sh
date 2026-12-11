#!/usr/bin/env bash
set -euo pipefail

# Vendors pg_waldump into assets/tools/<arch>/postgresql/postgresql-<major>/bin/.
# The postgresql-client packages do not ship it; it comes from the postgresql-<major> server package.
# Usage: fetch-pg-waldump.sh [amd64|arm64 ...]   (default: both)

REPO_ROOT="$(cd "$(dirname "${BASH_SOURCE[0]}")/../.." && pwd)"
VERSIONS="17 18 19"
ARCHES=("$@")
[ ${#ARCHES[@]} -gt 0 ] || ARCHES=(amd64 arm64)

for arch in "${ARCHES[@]}"; do
  docker run --rm --platform "linux/$arch" \
    -e VERSIONS="$VERSIONS" -e ARCH="$arch" \
    -v "$REPO_ROOT/assets/tools/$arch/postgresql:/out" \
    debian:trixie bash -euo pipefail -c '
      apt-get update -qq
      DEBIAN_FRONTEND=noninteractive apt-get install -y -qq curl ca-certificates >/dev/null
      curl -fsSL https://www.postgresql.org/media/keys/ACCC4CF8.asc -o /etc/apt/trusted.gpg.d/pgdg.asc
      echo "deb https://apt.postgresql.org/pub/repos/apt trixie-pgdg main" > /etc/apt/sources.list.d/pgdg.list
      apt-get update -qq
      cd "$(mktemp -d)"
      for v in $VERSIONS; do
        apt-get download "postgresql-$v" >/dev/null
        dpkg-deb -x "postgresql-$v"_*.deb "extract-$v"
        install -D -m 755 "extract-$v/usr/lib/postgresql/$v/bin/pg_waldump" "/out/postgresql-$v/bin/pg_waldump"
        echo "$ARCH postgresql-$v <- $(ls "postgresql-$v"_*.deb)"
        ldd "/out/postgresql-$v/bin/pg_waldump"
      done
    '
done
