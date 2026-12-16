# Seed instructions


```bash
make seed-mongo     
make seed-mongo-auth  
make seed-mysql      
make seed-mysql-1gb    
make seed-postgres      
make seed-postgres-1gb  
make seed-all   
make seed-sqlite   
make seed-sqlite SEED=big   
just seed-files-1gb
```

## MSSQL backup formats

```bash
just seed-mssql
```

`databases.json` has one entry per format, all on `myappdb`. The `bak` entries use the folder `/var/opt/mssql/backup`, which the seed creates and `rust-dev` sees at `/mssql-shared/backup`. If your container is older than that mount, run `docker compose up -d rust-app`.

| Entry | Options | Backup file |
|---|---|---|
| Test database 13 - MsSQL | none | `.dacpac` |
| Test database 15 - MsSQL BACPAC | `backup_format: bacpac` | `.bacpac` |
| Test database 16 - MsSQL BAK | `backup_format: bak` | `.bak` |
| Test database 17 - MsSQL BAK Verify | `backup_format: bak`, `bak_verify: true` | `.bak`, with `RESTORE VERIFYONLY` in the job log |

## Verify commands 

### Sqlite

```bash
docker exec -it db-sqlite sqlite3 /workspace/data/app.db "SELECT * FROM users LIMIT 10;"  
```

```bash
docker exec -it db-sqlite sqlite3 /workspace/data/app.db "SELECT name FROM sqlite_master WHERE type='table';"
```

```bash
docker compose -f docker-compose.test.yml run agent-test bash -c "cargo clean && cargo test" 
```
## IBM Db2

```bash
docker compose -f docker-compose.databases.yml up -d db-db2   # first start takes a few minutes ("Setup has completed.")
just seed-db2
just test-db2
just test-db2-remote
```

The agent backs up Db2 with the `db2` command line processor of the Db2 server, so it must run on that server (`rust-dev` cannot reach `db-db2` this way). `just seed-db2` fills `TESTDB` (archive logging, online backups) and creates `CIRCDB` (circular logging, offline backups) with `customers`, `orders` and the view `customer_totals`. `Test database - IBM Db2` in `databases.json` only answers when the agent runs inside `db-db2`; from `rust-dev` it shows as unreachable. `just test-db2` builds the tests as a static binary, copies it into `db-db2` and runs the Db2 tests as root (the agent switches to `db2inst1`): `TESTDB` with `username`/`password` (`db2inst1`/`changeme`), `CIRCDB` with operating system authentication only. Each run backs up, restores in place and restores into `PBCOPY` (created by the seed).

`just test-db2-remote` runs the same tests from `db-db2-client`, a Db2 client container (client instance `db2inst1`) that reaches `db-db2` over the network (remote mode: `host` set) and shares the `db2-shared` volume with it (`/shared` on the server, `/agent-shared` on the client). Both runs use `username`/`password`, which remote mode requires.

## Supabase

```bash
docker compose -f docker-compose.databases.yml up -d db-supabase
just seed-supabase
```

`Test database - Supabase` in `databases.json` targets `db-supabase` (image `supabase/postgres`, user `postgres`, not superuser, with the `auth` and `storage` schemas). The seed creates `public.todos` with row level security, a user in `auth.users` and the login role `app_reader`. A backup holds `roles.sql`, `schema.sql` and `data.sql` from `supabase db dump` (Supabase CLI, shipped in the agent image). A restore replays them with `psql --single-transaction` and only succeeds on a new, empty Supabase project.
