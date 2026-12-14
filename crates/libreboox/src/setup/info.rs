//! What libreboox keeps about a tablet set up over USB (table `setup_info`): the companion version
//! setup installed, when setup last reported, and when its `finish` step last reported ok. There is
//! no Undo and no setup record (spec 2026-12-14-minimal-companion-design §7a): the companion's
//! Unenroll is the only way back.

use std::collections::HashMap;

use oc_kit::OcError;

use crate::error::Error;
use crate::store::Store;

/// One tablet's setup, for the Devices page and `signed-in`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SetupInfo {
    pub companion: Option<String>,
    pub updated_at: i64,
    /// When `finish` last reported ok; `signed-in` counts sign-ins from then.
    pub finished_at: Option<i64>,
}

/// The companion version as stored: only `[A-Za-z0-9._+() -]`, at most 100 characters.
pub fn clean(s: &str) -> String {
    s.chars().filter(|c| c.is_ascii_alphanumeric() || "._+() -".contains(*c)).take(100).collect()
}

impl Store {
    pub async fn setup_info(&self, installation: &str) -> Result<Option<SetupInfo>, Error> {
        let row = sqlx::query!(
            "SELECT companion, updated_at, finished_at FROM setup_info WHERE installation_id = ?",
            installation
        )
        .fetch_optional(self.pool())
        .await
        .map_err(OcError::from)?;
        Ok(row.map(|r| SetupInfo { companion: r.companion, updated_at: r.updated_at, finished_at: r.finished_at }))
    }

    /// Notes one step report: always the time; an ok `finish` as the finish time; a companion
    /// version when given (Setup's provision and Update's grant, once the companion is installed).
    pub async fn note_setup(
        &self,
        installation: &str,
        step: &str,
        ok: Option<bool>,
        companion: Option<String>,
    ) -> Result<(), Error> {
        let now = (self.clock)();
        let finished = (step == "finish" && ok == Some(true)).then_some(now);
        sqlx::query!(
            "INSERT INTO setup_info (installation_id, companion, updated_at, finished_at) VALUES (?, ?, ?, ?)
             ON CONFLICT(installation_id) DO UPDATE SET
               companion = coalesce(excluded.companion, setup_info.companion),
               updated_at = excluded.updated_at,
               finished_at = coalesce(excluded.finished_at, setup_info.finished_at)",
            installation,
            companion,
            now,
            finished
        )
        .execute(self.pool())
        .await
        .map_err(OcError::from)?;
        Ok(())
    }

    /// The setup of each device set up over USB, by device id.
    pub async fn setup_infos(&self) -> Result<HashMap<String, SetupInfo>, Error> {
        let rows = sqlx::query!(
            r#"SELECT d.id AS "id!", s.companion, s.updated_at, s.finished_at FROM device d
               JOIN setup_info s ON s.installation_id = d.installation_id"#
        )
        .fetch_all(self.pool())
        .await
        .map_err(OcError::from)?;
        Ok(rows
            .into_iter()
            .map(|r| (r.id, SetupInfo { companion: r.companion, updated_at: r.updated_at, finished_at: r.finished_at }))
            .collect())
    }
}
