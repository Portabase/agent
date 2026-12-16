set dotenv-load := true
set shell := ["bash", "-cu"]

CLUSTER_SCRIPT := "docker/entrypoints/app-dev-entrypoint.sh"

up:
    bash {{CLUSTER_SCRIPT}}

seed-mongo:
    echo "Seeding MongoDB..."
    bash ./scripts/mongo/seed-mongo.sh

seed-mongo-auth:
    echo "Seeding MongoDB with auth..."
    bash ./scripts/mongo/seed-mongo.sh auth

seed-mysql:
    echo "Seeding MySQL..."
    mysql -h 127.0.0.1 -P "$MYSQL_PORT" -u "$MYSQL_USER" -p"$MYSQL_PASSWORD" "$MYSQL_DB" < ./scripts/mysql/seed-mysql.sql

seed-mysql-1gb:
    echo "Seeding MySQL (1GB)..."
    mysql -h 127.0.0.1 -P "$MYSQL_PORT" -u "$MYSQL_USER" -p"$MYSQL_PASSWORD" "$MYSQL_DB" < ./scripts/mysql/seed-1gb.sql

seed-postgres:
    echo "Seeding Postgres..."
    docker exec -i -e PGPASSWORD="$PG_PASSWORD" "$PG_CONTAINER" \
        psql -U "$PG_USER" -d "$PG_DB" < ./scripts/postgres/seed.sql

seed-postgres-1gb:
    echo "Seeding Postgres (1GB)..."
    docker exec -i -e PGPASSWORD="$PG_PASSWORD" "$PG_CONTAINER" \
        psql -U "$PG_USER" -d "$PG_DB" < ./scripts/postgres/seed-1gb.sql

# Physical incremental source (databases.json: "Test database - PostgreSQL physical incremental")
seed-postgres-physical-1gb:
    echo "Seeding db-postgres-physical (~1GB)..."
    docker exec -i db-postgres-physical psql -v ON_ERROR_STOP=1 -U devuser -d devdb_physical < ./scripts/postgres/seed-physical-1gb.sql

# Keeps writing to db-postgres-physical (Ctrl-C to stop): each backup taken meanwhile is a real incremental
load-postgres-physical interval="10" rows="5000":
    sh ./scripts/postgres/physical-load.sh {{interval}} {{rows}}

# Rewrites the first 20k rows and appends 10k: the next physical backup is a small incremental
churn-postgres-physical:
    docker exec -i db-postgres-physical psql -v ON_ERROR_STOP=1 -U devuser -d devdb_physical \
        -c "UPDATE events SET payload = md5(random()::text) || substr(payload, 33) WHERE id <= 20000" \
        -c "INSERT INTO events (kind, payload) SELECT 'audit', md5(random()::text) FROM generate_series(1, 10000)"

# Point-in-time recovery source (databases.json: "Test database - PostgreSQL PITR").
# Each run adds one mark and prints its time: restore to a time between two marks
seed-postgres-pitr:
    docker exec -i db-postgres-pitr psql -v ON_ERROR_STOP=1 -U devuser -d devdb_pitr < ./scripts/postgres/seed-pitr.sql

seed-sqlite:
    echo "Seeding SQLite..."
    bash ./scripts/sqlite/seed.sh
    echo "Done"

seed-firebird:
    echo "Seeding Firebird..."
    docker exec -i db-firebird isql -user alice -password fake_password /var/lib/firebird/data/mirror.fdb < ./scripts/firebird/seed.sql

    echo "Verifying Firebird tables..."
    echo "SELECT RDB\$RELATION_NAME FROM RDB\$RELATIONS WHERE RDB\$SYSTEM_FLAG = 0 AND RDB\$VIEW_BLR IS NULL;" \
    | docker exec -i db-firebird isql -user alice -password fake_password /var/lib/firebird/data/mirror.fdb

seed-firebird-large:
    echo "Seeding Firebird..."
    docker exec -i db-firebird isql -user alice -password fake_password /var/lib/firebird/data/mirror.fdb < ./scripts/firebird/seed-large.sql

    echo "Verifying Firebird tables..."
    echo "SELECT RDB\$RELATION_NAME FROM RDB\$RELATIONS WHERE RDB\$SYSTEM_FLAG = 0 AND RDB\$VIEW_BLR IS NULL;" \
    | docker exec -i db-firebird isql -user alice -password fake_password /var/lib/firebird/data/mirror.fdb

seed-mssql:
    echo "Seeding MSSQL..."
    docker exec -i rust-dev sqlcmd -S "db-mssql,1433" -U sa -P "$MSSQL_SA_PASSWORD" -N disable -i /app/scripts/mssql/seed.sql
    echo "Done"

seed-db2:
    echo "Seeding Db2 TESTDB (archive logging) and CIRCDB (circular logging)..."
    docker cp ./scripts/db2/seed.sql db-db2:/tmp/portabase-seed.sql
    docker exec db-db2 su - db2inst1 -c "db2 list db directory | grep -q CIRCDB || db2 create database CIRCDB"
    docker exec db-db2 su - db2inst1 -c "db2 list db directory | grep -q PBCOPY || db2 create database PBCOPY"
    docker exec db-db2 su - db2inst1 -c "db2 connect to TESTDB > /dev/null && db2 -tvf /tmp/portabase-seed.sql"
    docker exec db-db2 su - db2inst1 -c "db2 connect to CIRCDB > /dev/null && db2 -tvf /tmp/portabase-seed.sql"
    echo "Done"

# Db2 runs on the agent's Db2 server: the tests run inside db-db2 as a static (musl) binary.
test-db2:
    docker run --rm --platform linux/amd64 -v "$PWD":/src:ro -v "$PWD/target/musl":/target -w /src -e CARGO_TARGET_DIR=/target rust:1.98 sh -c 'apt-get update -qq && apt-get install -y -qq musl-tools cmake > /dev/null && rustup target add x86_64-unknown-linux-musl > /dev/null && cargo test --no-run --target x86_64-unknown-linux-musl --bin app 2>&1 | sed -n "s|.*Executable unittests src/main.rs (\(.*\))|\1|p" | xargs -I{} cp {} /target/agent-tests'
    docker cp ./target/musl/agent-tests db-db2:/tmp/agent-tests
    docker exec -e DB2_TEST_DATABASE=TESTDB -e DB2_TEST_PASSWORD=changeme -e APP_ENV=test -e EDGE_KEY= -w /tmp db-db2 /tmp/agent-tests tests::domain::db2 --test-threads=1
    docker exec -e DB2_TEST_DATABASE=CIRCDB -e APP_ENV=test -e EDGE_KEY= -w /tmp db-db2 /tmp/agent-tests tests::domain::db2 --test-threads=1

# Db2 from a remote client: the tests run in db-db2-client, which reaches db-db2 over the network and shares db2-shared with it.
test-db2-remote:
    docker run --rm --platform linux/amd64 -v "$PWD":/src:ro -v "$PWD/target/musl":/target -w /src -e CARGO_TARGET_DIR=/target rust:1.98 sh -c 'apt-get update -qq && apt-get install -y -qq musl-tools cmake > /dev/null && rustup target add x86_64-unknown-linux-musl > /dev/null && cargo test --no-run --target x86_64-unknown-linux-musl --bin app 2>&1 | sed -n "s|.*Executable unittests src/main.rs (\(.*\))|\1|p" | xargs -I{} cp {} /target/agent-tests'
    docker cp ./target/musl/agent-tests db-db2-client:/tmp/agent-tests
    docker exec -e DB2_TEST_HOST=db-db2 -e DB2_TEST_SERVER_PATH=/shared -e DB2_TEST_AGENT_PATH=/agent-shared -e DB2_TEST_DATABASE=TESTDB -e DB2_TEST_PASSWORD=changeme -e APP_ENV=test -e EDGE_KEY= -w /tmp db-db2-client /tmp/agent-tests tests::domain::db2 --test-threads=1
    docker exec -e DB2_TEST_HOST=db-db2 -e DB2_TEST_SERVER_PATH=/shared -e DB2_TEST_AGENT_PATH=/agent-shared -e DB2_TEST_DATABASE=CIRCDB -e DB2_TEST_PASSWORD=changeme -e APP_ENV=test -e EDGE_KEY= -w /tmp db-db2-client /tmp/agent-tests tests::domain::db2 --test-threads=1

seed-supabase:
    echo "Seeding Supabase..."
    docker exec -i -e PGPASSWORD=changeme db-supabase psql -h localhost -U postgres -d postgres -v ON_ERROR_STOP=1 < ./scripts/supabase/seed.sql
    echo "Done"

seed-all:
    just seed-mongo
    just seed-mysql
    just seed-postgres
    just seed-postgres-1gb
    just seed-sqlite
    just seed-mongo
    just seed-firebird
    just seed-mssql
    just seed-db2
    just seed-supabase

test:
    echo "Build test image (with grcov included)"
    docker compose -f docker-compose.test.yml build agent-test
    echo "Start agent-test container"
    docker compose -f docker-compose.test.yml up -d agent-test
    echo "Run tests inside container"
    docker compose -f docker-compose.test.yml exec -e CARGO_INCREMENTAL -e RUSTFLAGS -e LLVM_PROFILE_FILE agent-test bash -c "cargo test --verbose && sync"
    echo "Down volumes tests databases"
    docker compose -f docker-compose.test.yml down --volumes

seed-files:
    for d in archive snapshot sync; do mkdir -p test-files/$d && echo one > test-files/$d/a.txt && echo two > test-files/$d/b.txt; done

seed-files-1gb:
    echo "Seeding files sources (1GB each)..."
    bash ./scripts/files/seed-1gb.sh
