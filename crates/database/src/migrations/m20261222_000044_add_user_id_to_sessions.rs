use sea_orm_migration::prelude::*;

#[derive(DeriveMigrationName)]
pub struct Migration;

#[async_trait::async_trait]
impl MigrationTrait for Migration {
    async fn up(&self, manager: &SchemaManager) -> Result<(), DbErr> {
        // SQLite only supports one column per ALTER TABLE statement.
        manager
            .alter_table(
                Table::alter()
                    .table(Sessions::Table)
                    .add_column(ColumnDef::new(Sessions::UserId).big_integer().null())
                    .to_owned(),
            )
            .await?;

        manager
            .create_index(
                Index::create()
                    .name("idx_sessions_user_id")
                    .table(Sessions::Table)
                    .col(Sessions::UserId)
                    .to_owned(),
            )
            .await?;

        // Existing sessions have no recorded owner, so they could not be ended
        // per user; invalidate them.
        manager.exec_stmt(Query::delete().from_table(Sessions::Table).to_owned()).await
    }

    async fn down(&self, _manager: &SchemaManager) -> Result<(), DbErr> {
        Ok(())
    }
}

#[derive(DeriveIden)]
enum Sessions {
    Table,
    UserId,
}

#[cfg(test)]
mod tests {
    use sea_orm::{ConnectionTrait, Database, DbBackend, Statement};
    use sea_orm_migration::MigratorTrait;

    use crate::migrations::Migrator;

    async fn session_count(db: &sea_orm::DatabaseConnection) -> i64 {
        let row = db
            .query_one_raw(Statement::from_string(DbBackend::Sqlite, "SELECT COUNT(*) AS c FROM sessions"))
            .await
            .unwrap()
            .unwrap();
        row.try_get::<i64>("", "c").unwrap()
    }

    #[tokio::test]
    async fn test_migration_000044_clears_sessions() {
        let db = Database::connect("sqlite::memory:").await.unwrap();
        Migrator::up(&db, Some(43)).await.unwrap();

        db.execute_raw(Statement::from_string(
            DbBackend::Sqlite,
            "INSERT INTO sessions (id, session, expires_at, created_at) VALUES ('s1', '{}', '2030-01-01T00:00:00+00:00', '2026-01-01T00:00:00+00:00')",
        ))
        .await
        .unwrap();
        assert_eq!(session_count(&db).await, 1);

        Migrator::up(&db, None).await.unwrap();

        assert_eq!(session_count(&db).await, 0);
    }
}
