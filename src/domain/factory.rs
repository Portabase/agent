use crate::domain::docker_volume::database::DockerVolumeDatabase;
use crate::domain::files::database::FilesDatabase;
use crate::domain::mongodb::database::MongoDatabase;
use crate::domain::mysql::database::MySQLDatabase;
use crate::domain::postgres::cluster::database::PostgresClusterDatabase;
use crate::domain::postgres::database::PostgresDatabase;
use crate::domain::postgres::{detect_format_from_file, detect_format_from_size};
use crate::domain::redis::database::RedisDatabase;
use crate::domain::sqlite::database::SqliteDatabase;
use crate::domain::valkey::database::ValkeyDatabase;
use crate::domain::firebird::database::FirebirdDatabase;
use crate::domain::mariadb::database::MariaDBDatabase;
use crate::domain::mssql::database::MssqlDatabase;
use crate::domain::db2::database::Db2Database;
use crate::domain::supabase::database::SupabaseDatabase;
use crate::services::backup::logger::JobLogger;
use crate::services::config::{DatabaseConfig, DbType};
use anyhow::Result;
use std::path::{Path, PathBuf};
use std::sync::Arc;

#[async_trait::async_trait]
pub trait Database: Send + Sync {
    fn file_extension(&self) -> &'static str;
    async fn ping(&self) -> Result<bool>;
    async fn backup(&self, backup_dir: &Path, logger: Arc<JobLogger>) -> Result<PathBuf>;
    async fn restore(&self, restore_file: &Path, logger: Arc<JobLogger>) -> Result<()>;
}

pub struct DatabaseFactory;

impl DatabaseFactory {
    pub async fn create_for_backup(cfg: DatabaseConfig) -> Arc<dyn Database> {
        match cfg.db_type {
            DbType::Postgresql => {
                let format = detect_format_from_size(&cfg).await;
                Arc::new(PostgresDatabase::new(cfg, format))
            }
            DbType::PostgresqlCluster => Arc::new(PostgresClusterDatabase::new(cfg)),
            DbType::Mysql => Arc::new(MySQLDatabase::new(cfg)),
            DbType::Mariadb => Arc::new(MariaDBDatabase::new(cfg)),
            DbType::MongoDB => Arc::new(MongoDatabase::new(cfg)),
            DbType::Sqlite => Arc::new(SqliteDatabase::new(cfg)),
            DbType::Redis => Arc::new(RedisDatabase::new(cfg)),
            DbType::Valkey => Arc::new(ValkeyDatabase::new(cfg)),
            DbType::Firebird => Arc::new(FirebirdDatabase::new(cfg)),
            DbType::Mssql => Arc::new(MssqlDatabase::new(cfg)),
            DbType::DockerVolume => Arc::new(DockerVolumeDatabase::new(cfg)),
            DbType::Files => Arc::new(FilesDatabase::new(cfg)),
            DbType::Db2 => Arc::new(Db2Database::new(cfg)),
            DbType::Supabase => Arc::new(SupabaseDatabase::new(cfg)),
        }
    }

    pub async fn create_for_restore(cfg: DatabaseConfig, restore_file: &Path) -> Arc<dyn Database> {
        match cfg.db_type {
            DbType::Postgresql => {
                let format = detect_format_from_file(restore_file);
                Arc::new(PostgresDatabase::new(cfg, format))
            }
            DbType::PostgresqlCluster => Arc::new(PostgresClusterDatabase::new(cfg)),
            DbType::Mysql => Arc::new(MySQLDatabase::new(cfg)),
            DbType::Mariadb => Arc::new(MariaDBDatabase::new(cfg)),
            DbType::MongoDB => Arc::new(MongoDatabase::new(cfg)),
            DbType::Sqlite => Arc::new(SqliteDatabase::new(cfg)),
            DbType::Redis => Arc::new(RedisDatabase::new(cfg)),
            DbType::Valkey => Arc::new(ValkeyDatabase::new(cfg)),
            DbType::Firebird => Arc::new(FirebirdDatabase::new(cfg)),
            DbType::Mssql => Arc::new(MssqlDatabase::new(cfg)),
            DbType::DockerVolume => Arc::new(DockerVolumeDatabase::new(cfg)),
            DbType::Files => Arc::new(FilesDatabase::new(cfg)),
            DbType::Db2 => Arc::new(Db2Database::new(cfg)),
            DbType::Supabase => Arc::new(SupabaseDatabase::new(cfg)),
        }
    }
}
