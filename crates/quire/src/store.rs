use std::path::Path;

use oc_kit::OcError;
use sqlx::SqlitePool;

use crate::error::Error;

#[derive(Clone)]
pub struct Store {
    pool: SqlitePool,
}

impl Store {
    /// Opens `quire.sqlite` in `data_dir` and runs the kit's migrations, then quire's.
    pub async fn open(data_dir: &Path) -> Result<Self, Error> {
        let pool = oc_kit::db::connect(data_dir, "quire.sqlite").await?;
        oc_kit::db::migrate_kit(&pool).await?;
        let mut m = sqlx::migrate!("./migrations");
        m.set_ignore_missing(true);
        m.run(&pool).await.map_err(OcError::internal)?;
        Ok(Self { pool })
    }

    pub fn pool(&self) -> &SqlitePool {
        &self.pool
    }
}
