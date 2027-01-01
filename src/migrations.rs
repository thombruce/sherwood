//! `Site::migrations`, behind the `sqlx` feature: a site's sqlx migrations
//! run before it serves, and before any command but `help` and `migrate`,
//! and as the `migrate` command.

use std::future::Future;
use std::pin::Pin;
use std::sync::Arc;

use sqlx::migrate::{Migrate, Migrator};
use sqlx::{Database, Pool};

// The site's migrations bound to its pool: run them, or say why not.
pub type MigrateFn =
    Arc<dyn Fn() -> Pin<Box<dyn Future<Output = Result<(), String>> + Send>> + Send + Sync>;

pub fn boxed<DB>(migrator: Migrator, pool: Pool<DB>) -> MigrateFn
where
    DB: Database,
    DB::Connection: Migrate,
{
    let migrator = Arc::new(migrator);
    Arc::new(move || {
        let (migrator, pool) = (Arc::clone(&migrator), pool.clone());
        Box::pin(async move {
            migrator
                .run(&pool)
                .await
                .map_err(|err| format!("migrating the database: {err}"))
        })
    })
}

// What runs before `args` does: nothing for `help` (which needs no
// database) or `migrate` (which is the migrating).
pub fn first(args: &[String]) -> bool {
    !matches!(
        args.first().map(String::as_str),
        Some("help" | "--help" | "-h" | "migrate")
    )
}

// Tests are allowed to panic (asserts); the panic-restriction lints target the
// long-running server, not the test harness.
#[cfg(all(test, feature = "testing"))]
#[allow(clippy::panic_in_result_fn)]
mod tests {
    use include_dir::Dir;
    use sqlx::SqlitePool;
    use sqlx::sqlite::SqlitePoolOptions;

    use crate::testing::command;
    use crate::{Error, Site};

    type TestResult = Result<(), Box<dyn std::error::Error>>;

    static NONE: Dir = Dir::new("", &[]);

    // One connection: an in-memory SQLite database is per connection.
    async fn memory() -> Result<SqlitePool, sqlx::Error> {
        SqlitePoolOptions::new()
            .max_connections(1)
            .connect("sqlite::memory:")
            .await
    }

    // How many tables are named `name`.
    async fn tables(pool: &SqlitePool, name: &str) -> Result<i64, sqlx::Error> {
        sqlx::query_scalar("SELECT COUNT(*) FROM sqlite_master WHERE type = 'table' AND name = ?")
            .bind(name)
            .fetch_one(pool)
            .await
    }

    fn counting(pool: &SqlitePool) -> Site<SqlitePool> {
        Site::with_state(&NONE, pool.clone())
            .migrations(sqlx::migrate!("./fixtures-migrations"), pool.clone())
            .command("count", "", "how many things", |ctx| async move {
                sqlx::query_scalar::<_, i64>("SELECT COUNT(*) FROM things")
                    .fetch_one(&ctx.state)
                    .await
                    .map(|n| n.to_string())
            })
    }

    // `help` touches no database; any other command finds its tables, the
    // migrations run first; `migrate` runs them (again: nothing to do).
    #[tokio::test]
    async fn migrations_run_before_commands_and_as_migrate() -> TestResult {
        let pool = memory().await?;
        let site = counting(&pool);
        let help = command(&site, "help", &[], "").await?;
        assert!(
            help.contains("migrate  bring the database up to date"),
            "{help}"
        );
        assert_eq!(tables(&pool, "things").await?, 0, "help doesn't migrate");
        assert_eq!(command(&site, "count", &[], "").await, Ok("0".to_owned()));
        assert_eq!(tables(&pool, "things").await?, 1);
        assert_eq!(
            command(&site, "migrate", &[], "").await,
            Ok("Migrated.".to_owned())
        );

        let fresh = memory().await?;
        assert_eq!(
            command(&counting(&fresh), "migrate", &[], "").await,
            Ok("Migrated.".to_owned())
        );
        assert_eq!(tables(&fresh, "things").await?, 1);
        Ok(())
    }

    // A failed migration stops the command, saying why; migrations given
    // twice fail `load` (`migrate` registered twice).
    #[tokio::test]
    async fn a_failed_migration_stops_and_twice_is_refused() -> TestResult {
        let pool = memory().await?;
        let broken = Site::with_state(&NONE, pool.clone())
            .migrations(sqlx::migrate!("./fixtures-migrations-bad"), pool.clone())
            .command("hello", "", "", |_| async {
                Ok::<_, String>("hello".to_owned())
            });
        let said = command(&broken, "hello", &[], "").await;
        assert!(
            matches!(&said, Err(why) if why.starts_with("migrating the database")),
            "{said:?}"
        );
        let twice =
            counting(&pool).migrations(sqlx::migrate!("./fixtures-migrations"), pool.clone());
        assert!(
            matches!(twice.load(), Err(Error::Content(msg)) if msg.starts_with("command migrate is registered twice"))
        );
        Ok(())
    }
}
