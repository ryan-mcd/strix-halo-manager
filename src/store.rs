use crate::{
    domain::{Action, Model, Profile, Revision, Runtime},
    now,
    orchestration::ApprovedPlan,
    telemetry::{Benchmark, Sample},
};
use rusqlite::{Connection, OptionalExtension, Transaction, params};
use serde::{Serialize, de::DeserializeOwned};
use std::{io, path::Path, time::Duration};

pub type Result<T> = std::result::Result<T, Box<dyn std::error::Error + Send + Sync>>;

#[derive(Debug, Serialize)]
pub struct Job {
    pub id: i64,
    pub action: Action,
    pub phase: String,
    pub error: Option<String>,
    pub created: i64,
    pub updated: i64,
    pub cancel: bool,
}

#[derive(Serialize)]
pub struct JobEvent {
    pub timestamp: i64,
    pub role: String,
    pub event: String,
}

#[derive(Debug, Default, Serialize)]
pub struct Deployment {
    pub desired: Option<String>,
    pub active: Option<String>,
    pub last_good: Option<String>,
    pub previous_good: Option<String>,
    pub last_failure: Option<String>,
}

pub struct Store(Connection);

pub(crate) struct SwitchIntent {
    pub job: i64,
    pub backend: String,
    pub target: String,
    pub previous: Option<String>,
    pub failure: Option<String>,
}

fn parse<T: DeserializeOwned>(data: String) -> rusqlite::Result<T> {
    serde_json::from_str(&data).map_err(|error| {
        rusqlite::Error::FromSqlConversionFailure(0, rusqlite::types::Type::Text, Box::new(error))
    })
}

impl Store {
    pub fn open(path: &Path, recover: bool) -> Result<Self> {
        Self::open_with_recovery(path, recover, false)
    }

    pub fn open_for_platform_driver(path: &Path) -> Result<Self> {
        Self::open_with_recovery(path, true, true)
    }

    fn open_with_recovery(path: &Path, recover: bool, retry_imports: bool) -> Result<Self> {
        let mut db = Connection::open(path)?;
        db.busy_timeout(Duration::from_secs(2))?;
        db.execute_batch("PRAGMA journal_mode = WAL; PRAGMA synchronous = FULL; PRAGMA journal_size_limit = 4194304; PRAGMA wal_autocheckpoint = 64; PRAGMA foreign_keys = ON;")?;
        let version: i64 = db.query_row("PRAGMA user_version", [], |row| row.get(0))?;
        if version > 3 {
            return Err(io::Error::other("database schema is newer than this binary").into());
        }
        if version == 0 {
            let tx = db.transaction()?;
            tx.execute_batch(include_str!("migration-v1.sql"))?;
            tx.commit()?;
        }
        if version < 2 {
            let tx = db.transaction()?;
            tx.execute_batch(include_str!("migration-v2.sql"))?;
            tx.commit()?;
        }
        if version < 3 {
            let tx = db.transaction()?;
            tx.execute_batch(include_str!("migration-v3.sql"))?;
            tx.commit()?;
        }
        db.execute_batch("PRAGMA max_page_count = 24576;")?;
        if recover {
            let tx = db.transaction()?;
            let timestamp = now();
            tx.execute(
                "UPDATE jobs SET phase='queued', updated=?1 WHERE phase='deleting'",
                [timestamp],
            )?;
            if retry_imports {
                tx.execute(
                    "INSERT INTO audit(timestamp,role,event,job)
                      SELECT ?1,'system','resuming_driver_import',id FROM jobs
                      WHERE phase='fetching' AND json_extract(action,'$.action')='import'",
                    [timestamp],
                )?;
                tx.execute(
                    "UPDATE jobs SET phase='queued', updated=?1
                     WHERE phase='fetching' AND json_extract(action,'$.action')='import'",
                    [timestamp],
                )?;
            }
            tx.execute(
                "UPDATE deployment SET active=NULL WHERE singleton=1 AND EXISTS (SELECT 1 FROM switch_intent)",
                [],
            )?;
            if tx.execute(
                "INSERT INTO audit(timestamp,role,event,job)
                 SELECT ?1,'system','interrupted_reconcile_host',id FROM jobs
                 WHERE phase NOT IN ('queued','succeeded','failed','cancelled')
                   AND id NOT IN (SELECT job FROM switch_intent)",
                [timestamp],
            )? > 0
            {
                tx.execute(
                    "UPDATE deployment SET active=NULL, last_failure='interrupted_reconcile_host'
                     WHERE singleton=1 AND EXISTS (
                         SELECT 1 FROM jobs WHERE phase NOT IN ('queued','succeeded','failed','cancelled')
                         AND id NOT IN (SELECT job FROM switch_intent)
                         AND json_extract(action,'$.action') IN ('activate','stop','rollback')
                     )",
                    [],
                )?;
                tx.execute("UPDATE jobs SET phase='failed', error='interrupted_reconcile_host', updated=?1 WHERE phase NOT IN ('queued','succeeded','failed','cancelled') AND id NOT IN (SELECT job FROM switch_intent)", [timestamp])?;
                audit(&tx, "system", "recovered", None)?;
            }
            tx.commit()?;
        }
        Ok(Self(db))
    }

    pub fn driver_operation_namespace(&self) -> Result<String> {
        let id: String = self.0.query_row(
            "SELECT id FROM driver_operation_namespace WHERE singleton=1",
            [],
            |row| row.get(0),
        )?;
        if !crate::domain::hex_len(&id, 64) {
            return Err(io::Error::other("invalid driver operation namespace").into());
        }
        Ok(id)
    }

    fn save<T: Serialize>(&mut self, kind: &str, key: &str, data: &T) -> Result<bool> {
        let tx = self.0.transaction()?;
        let saved = Self::save_entry(&tx, kind, key, data)?;
        tx.commit()?;
        Ok(saved)
    }

    fn save_entry<T: Serialize>(
        tx: &Transaction<'_>,
        kind: &str,
        key: &str,
        data: &T,
    ) -> Result<bool> {
        let payload = serde_json::to_string(data)?;
        let existing: Option<String> = tx
            .query_row(
                "SELECT data FROM catalog WHERE kind=?1 AND key=?2",
                params![kind, key],
                |row| row.get(0),
            )
            .optional()?;
        if let Some(existing) = existing {
            return Ok(existing == payload);
        }
        let count: i64 = tx.query_row(
            "SELECT COUNT(*) FROM catalog WHERE kind=?1",
            [kind],
            |row| row.get(0),
        )?;
        if count >= 256 {
            return Err(io::Error::other("catalog capacity reached").into());
        }
        tx.execute(
            "INSERT INTO catalog(kind,key,data) VALUES (?1,?2,?3)",
            params![kind, key, payload],
        )?;
        audit(tx, "operator", kind, None)?;
        Ok(true)
    }

    fn get<T: DeserializeOwned>(&self, kind: &str, key: &str) -> Result<Option<T>> {
        Ok(self
            .0
            .query_row(
                "SELECT data FROM catalog WHERE kind=?1 AND key=?2",
                params![kind, key],
                |row| parse(row.get(0)?),
            )
            .optional()?)
    }

    fn list<T: DeserializeOwned>(&self, kind: &str) -> Result<Vec<T>> {
        let mut statement = self
            .0
            .prepare("SELECT data FROM catalog WHERE kind=?1 ORDER BY key")?;
        Ok(statement
            .query_map([kind], |row| parse(row.get(0)?))?
            .collect::<rusqlite::Result<_>>()?)
    }

    pub fn save_model(&mut self, model: &Model) -> Result<bool> {
        let tx = self.0.transaction()?;
        let saved = Self::save_model_entry(&tx, model)?;
        tx.commit()?;
        Ok(saved)
    }

    pub fn seed_model(&mut self, model: &Model) -> Result<bool> {
        let key = model.reference.key();
        if self.get::<bool>("deleted-model", &key)?.is_some() {
            return Ok(true);
        }
        self.save("model", &key, model)
    }

    fn save_model_entry(tx: &Transaction<'_>, model: &Model) -> Result<bool> {
        let key = model.reference.key();
        if !Self::save_entry(tx, "model", &key, model)? {
            return Ok(false);
        }
        tx.execute(
            "DELETE FROM catalog WHERE kind='deleted-model' AND key=?1",
            [key],
        )?;
        Ok(true)
    }
    pub fn save_runtime(&mut self, runtime: &Runtime) -> Result<bool> {
        self.save("runtime", &runtime.reference.key(), runtime)
    }
    pub fn save_profile(&mut self, profile: &Profile) -> Result<bool> {
        self.save("profile", &profile.id, profile)
    }
    pub fn save_approved_plan(&mut self, plan: &ApprovedPlan) -> Result<bool> {
        let tx = self.0.transaction()?;
        if !Self::save_model_entry(&tx, &plan.model)?
            || !Self::save_entry(&tx, "runtime", &plan.runtime.reference.key(), &plan.runtime)?
            || !Self::save_entry(&tx, "profile", &plan.profile.id, &plan.profile)?
            || !Self::save_entry(
                &tx,
                "registered-runtime",
                &plan.runtime.reference.key(),
                &plan.runtime,
            )?
        {
            return Ok(false);
        }
        tx.commit()?;
        Ok(true)
    }
    pub fn registered_runtime(&self, runtime: &Runtime) -> Result<bool> {
        Ok(self
            .get::<Runtime>("registered-runtime", &runtime.reference.key())?
            .as_ref()
            == Some(runtime))
    }
    pub fn model(&self, reference: &Revision) -> Result<Option<Model>> {
        self.get("model", &reference.key())
    }
    pub fn runtime(&self, reference: &Revision) -> Result<Option<Runtime>> {
        self.get("runtime", &reference.key())
    }
    pub fn profile(&self, id: &str) -> Result<Option<Profile>> {
        self.get("profile", id)
    }
    pub fn models(&self) -> Result<Vec<Model>> {
        self.list("model")
    }
    pub fn runtimes(&self) -> Result<Vec<Runtime>> {
        self.list("runtime")
    }
    pub fn profiles(&self) -> Result<Vec<Profile>> {
        self.list("profile")
    }

    pub fn model_deletion_pending(&self, model: &Revision) -> Result<bool> {
        Ok(self.0.query_row(
            "SELECT EXISTS(SELECT 1 FROM jobs WHERE phase IN ('queued','deleting')
             AND json_extract(action,'$.action')='delete_model'
             AND json_extract(action,'$.model.id')=?1 AND json_extract(action,'$.model.revision')=?2)",
            params![model.id, model.revision],
            |row| row.get(0),
        )?)
    }

    pub fn model_in_use(&self, model: &Revision) -> Result<bool> {
        Ok(self.0.query_row(
            "SELECT EXISTS(SELECT 1 FROM catalog, deployment WHERE kind='profile'
             AND key IN (active, desired) AND json_extract(data,'$.model.id')=?1
             AND json_extract(data,'$.model.revision')=?2)",
            params![model.id, model.revision],
            |row| row.get(0),
        )?)
    }

    pub fn delete_model(&mut self, model: &Revision) -> Result<()> {
        let tx = self.0.transaction()?;
        let key = model.key();
        tx.execute(
            "INSERT OR IGNORE INTO catalog(kind,key,data) VALUES ('deleted-model',?1,'true')",
            [&key],
        )?;
        tx.execute("DELETE FROM catalog WHERE kind='model' AND key=?1", [&key])?;
        tx.execute("DELETE FROM imports WHERE model=?1", [&key])?;
        tx.execute(
            "WITH removed(key) AS (
                SELECT key FROM catalog WHERE kind='profile' AND json_extract(data,'$.model.id')=?1
                      AND json_extract(data,'$.model.revision')=?2
            )
            UPDATE deployment SET
                active=CASE WHEN active IN removed THEN NULL ELSE active END,
                desired=CASE WHEN desired IN removed THEN NULL ELSE desired END,
                last_good=CASE WHEN last_good IN removed
                               THEN CASE WHEN previous_good NOT IN removed THEN previous_good END
                               ELSE last_good END,
                previous_good=CASE WHEN last_good IN removed OR previous_good IN removed
                                   THEN NULL ELSE previous_good END
            WHERE singleton=1",
            params![model.id, model.revision],
        )?;
        tx.execute(
            "DELETE FROM catalog WHERE kind='profile' AND json_extract(data,'$.model.id')=?1
             AND json_extract(data,'$.model.revision')=?2",
            params![model.id, model.revision],
        )?;
        audit(&tx, "system", "model_deleted", None)?;
        tx.commit()?;
        Ok(())
    }

    pub fn enqueue(&mut self, key: &str, action: &Action) -> Result<Enqueue> {
        let data = serde_json::to_string(action)?;
        let tx = self.0.transaction()?;
        if let Some((id, old)) = tx
            .query_row(
                "SELECT id,action FROM jobs WHERE request_key=?1",
                [key],
                |row| Ok((row.get(0)?, row.get::<_, String>(1)?)),
            )
            .optional()?
        {
            return Ok(if old == data {
                Enqueue::Accepted(id)
            } else {
                Enqueue::Conflict
            });
        }
        let pending: i64 = tx.query_row(
            "SELECT COUNT(*) FROM jobs WHERE phase NOT IN ('succeeded','failed','cancelled')",
            [],
            |row| row.get(0),
        )?;
        if pending >= 16 {
            return Ok(Enqueue::Full);
        }
        let timestamp = now();
        tx.execute("INSERT INTO jobs (request_key, action, phase, created, updated) VALUES (?1,?2,'queued',?3,?3)", params![key,data,timestamp])?;
        let id = tx.last_insert_rowid();
        audit(&tx, "operator", "queued", Some(id))?;
        tx.commit()?;
        Ok(Enqueue::Accepted(id))
    }

    pub fn claim(&mut self) -> Result<Option<Job>> {
        let tx = self.0.transaction()?;
        let job = tx.query_row("SELECT id,action,phase,error,created,updated,cancel FROM jobs WHERE phase='queued' ORDER BY id LIMIT 1", [], read_job).optional()?;
        if let Some(job) = &job {
            let phase = match job.action {
                Action::Import { .. } => "fetching",
                Action::DeleteModel { .. } => "deleting",
                Action::Benchmark => "benchmarking",
                _ => "preparing",
            };
            tx.execute(
                "UPDATE jobs SET phase=?2, updated=?3 WHERE id=?1",
                params![job.id, phase, now()],
            )?;
            audit(&tx, "system", phase, Some(job.id))?;
        }
        tx.commit()?;
        Ok(job)
    }

    pub fn jobs(&self) -> Result<Vec<Job>> {
        let mut statement = self.0.prepare("SELECT id,action,phase,error,created,updated,cancel FROM jobs ORDER BY id DESC LIMIT 40")?;
        Ok(statement
            .query_map([], read_job)?
            .collect::<rusqlite::Result<_>>()?)
    }

    pub fn job_log(&self, id: i64) -> Result<Option<(Job, Vec<JobEvent>)>> {
        let job = self
            .0
            .query_row(
                "SELECT id,action,phase,error,created,updated,cancel FROM jobs WHERE id=?1",
                [id],
                read_job,
            )
            .optional()?;
        let Some(job) = job else {
            return Ok(None);
        };
        let mut statement = self.0.prepare(
            "SELECT timestamp,role,event FROM (
                SELECT id,timestamp,role,event FROM audit WHERE job=?1 ORDER BY id DESC LIMIT 32
            ) ORDER BY id",
        )?;
        let events = statement
            .query_map([id], |row| {
                Ok(JobEvent {
                    timestamp: row.get(0)?,
                    role: row.get(1)?,
                    event: row.get(2)?,
                })
            })?
            .collect::<rusqlite::Result<_>>()?;
        Ok(Some((job, events)))
    }

    pub fn job_event(&mut self, id: i64, event: &str) -> Result<()> {
        let tx = self.0.transaction()?;
        audit(&tx, "system", event, Some(id))?;
        tx.commit()?;
        Ok(())
    }

    pub fn cancel(&mut self, id: i64) -> Result<bool> {
        let tx = self.0.transaction()?;
        let job: Option<(String, bool)> = tx
            .query_row("SELECT phase,cancel FROM jobs WHERE id=?1", [id], |row| {
                Ok((row.get(0)?, row.get(1)?))
            })
            .optional()?;
        let Some((phase, requested)) = job else {
            return Ok(false);
        };
        match phase.as_str() {
            "cancelled" => return Ok(true),
            "queued" | "fetching" => {}
            _ => return Ok(false),
        }
        if !requested {
            let (phase, event) = if phase == "queued" {
                ("cancelled", "cancelled")
            } else {
                ("fetching", "cancellation_requested")
            };
            tx.execute(
                "UPDATE jobs SET phase=?2, cancel=1, updated=?3 WHERE id=?1",
                params![id, phase, now()],
            )?;
            audit(&tx, "operator", event, Some(id))?;
        }
        tx.commit()?;
        Ok(true)
    }

    pub fn cancel_requested(&self, id: i64) -> Result<bool> {
        Ok(self
            .0
            .query_row("SELECT cancel FROM jobs WHERE id=?1", [id], |row| {
                row.get(0)
            })?)
    }

    pub(crate) fn activation_started(&self, id: i64) -> Result<bool> {
        Ok(self.0.query_row(
            "SELECT phase IN ('loading','readiness') FROM jobs WHERE id=?1",
            [id],
            |row| row.get(0),
        )?)
    }

    pub fn phase(&mut self, id: i64, phase: &str, error: Option<&str>) -> Result<()> {
        let tx = self.0.transaction()?;
        let terminal = matches!(phase, "succeeded" | "failed" | "cancelled");
        let modified = tx.execute(
            "UPDATE jobs SET phase=?2, error=?3, updated=?4 WHERE id=?1
                AND phase NOT IN ('succeeded','failed','cancelled')
                AND (NOT ?5 OR id NOT IN (SELECT job FROM switch_intent))",
            params![id, phase, error, now(), terminal],
        )?;
        if modified != 0 {
            audit(&tx, "system", phase, Some(id))?;
            if terminal {
                prune_jobs(&tx)?;
            }
        }
        tx.commit()?;
        Ok(())
    }

    pub fn deployment(&self) -> Result<Deployment> {
        Ok(self.0.query_row("SELECT desired,active,last_good,previous_good,last_failure FROM deployment WHERE singleton=1", [], |row| Ok(Deployment {
            desired:row.get(0)?, active:row.get(1)?, last_good:row.get(2)?, previous_good:row.get(3)?, last_failure:row.get(4)?,
        }))?)
    }

    pub fn desire(&mut self, profile: Option<&str>) -> Result<()> {
        self.0.execute(
            "UPDATE deployment SET desired=?1 WHERE singleton=1",
            [profile],
        )?;
        Ok(())
    }

    pub fn observe(&mut self, profile: Option<&str>) -> Result<()> {
        self.0.execute(
            "UPDATE deployment SET active=?1 WHERE singleton=1 AND active IS NOT ?1",
            [profile],
        )?;
        Ok(())
    }

    pub fn ready(&mut self, profile: &str) -> Result<()> {
        mark_ready(&self.0, profile)
    }

    pub fn failed_switch(&mut self, restored: Option<&str>, code: &'static str) -> Result<()> {
        self.0.execute(
            "UPDATE deployment SET desired=?1, active=?1, last_failure=?2 WHERE singleton=1",
            params![restored, code],
        )?;
        Ok(())
    }

    pub(crate) fn begin_switch(&mut self, intent: &SwitchIntent) -> Result<()> {
        let tx = self.0.transaction()?;
        tx.execute(
            "INSERT INTO switch_intent(singleton,job,backend,target,previous) VALUES (1,?1,?2,?3,?4)",
            params![intent.job, intent.backend, intent.target, intent.previous],
        )?;
        tx.execute(
            "UPDATE deployment SET desired=?1 WHERE singleton=1",
            [&intent.target],
        )?;
        tx.commit()?;
        Ok(())
    }

    pub(crate) fn pending_switch(&self) -> Result<Option<SwitchIntent>> {
        Ok(self
            .0
            .query_row(
                "SELECT job,backend,target,previous,failure FROM switch_intent WHERE singleton=1",
                [],
                |row| {
                    Ok(SwitchIntent {
                        job: row.get(0)?,
                        backend: row.get(1)?,
                        target: row.get(2)?,
                        previous: row.get(3)?,
                        failure: row.get(4)?,
                    })
                },
            )
            .optional()?)
    }

    pub(crate) fn switch_admission_held(&self) -> Result<bool> {
        Ok(self.0.query_row(
            "SELECT switch_fenced OR EXISTS (SELECT 1 FROM switch_intent) FROM deployment WHERE singleton=1",
            [],
            |row| row.get(0),
        )?)
    }

    pub(crate) fn record_switch_failure(&mut self, job: i64, error: &str) -> Result<()> {
        let tx = self.0.transaction()?;
        tx.execute(
            "UPDATE switch_intent SET failure=?2 WHERE job=?1",
            params![job, error],
        )?;
        audit(&tx, "system", error, Some(job))?;
        tx.commit()?;
        Ok(())
    }

    pub(crate) fn complete_switch(
        &mut self,
        intent: &SwitchIntent,
        ready: Option<&str>,
        failure: Option<&str>,
        fenced: bool,
    ) -> Result<()> {
        let tx = self.0.transaction()?;
        let phase = if let Some(failure) = failure {
            tx.execute(
                "UPDATE deployment SET active=?1, desired=?1, last_failure=?2, switch_fenced=?3 WHERE singleton=1",
                params![ready, failure, fenced],
            )?;
            "failed"
        } else {
            mark_ready(&tx, &intent.target)?;
            "succeeded"
        };
        if tx.execute("DELETE FROM switch_intent WHERE job=?1", [intent.job])? != 1 {
            return Err(io::Error::other("switch intent is missing").into());
        }
        tx.execute(
            "UPDATE jobs SET phase=?2, error=?3, updated=?4 WHERE id=?1",
            params![intent.job, phase, failure, now()],
        )?;
        audit(&tx, "system", phase, Some(intent.job))?;
        prune_jobs(&tx)?;
        tx.commit()?;
        Ok(())
    }

    pub fn imported(&self, model: &Revision) -> Result<bool> {
        Ok(self.0.query_row(
            "SELECT EXISTS(SELECT 1 FROM imports WHERE model=?1)",
            [model.key()],
            |row| row.get(0),
        )?)
    }

    pub fn mark_imported(&mut self, model: &Revision) -> Result<()> {
        self.0.execute(
            "INSERT OR IGNORE INTO imports(model, verified_at) VALUES (?1, ?2)",
            params![model.key(), now()],
        )?;
        Ok(())
    }

    pub fn forget_import(&mut self, model: &Revision) -> Result<()> {
        self.0
            .execute("DELETE FROM imports WHERE model=?1", [model.key()])?;
        Ok(())
    }

    pub fn imports(&self) -> Result<Vec<String>> {
        let mut statement = self.0.prepare("SELECT model FROM imports ORDER BY model")?;
        Ok(statement
            .query_map([], |row| row.get(0))?
            .collect::<rusqlite::Result<_>>()?)
    }

    pub fn sample(&mut self, sample: &Sample) -> Result<()> {
        let tx = self.0.transaction()?;
        tx.execute(
            "INSERT OR REPLACE INTO telemetry(timestamp, data) VALUES (?1,?2)",
            params![sample.timestamp, serde_json::to_string(sample)?],
        )?;
        tx.execute(
            "DELETE FROM telemetry WHERE timestamp < ?1",
            [sample.timestamp - 86_400],
        )?;
        tx.commit()?;
        Ok(())
    }

    pub fn history(&self) -> Result<Vec<Sample>> {
        let mut statement = self.0.prepare("SELECT data FROM (SELECT timestamp,data FROM telemetry ORDER BY timestamp DESC LIMIT 120) ORDER BY timestamp")?;
        Ok(statement
            .query_map([], |row| parse(row.get(0)?))?
            .collect::<rusqlite::Result<_>>()?)
    }

    pub fn add_benchmark(&mut self, job: i64, value: &Benchmark) -> Result<()> {
        let tx = self.0.transaction()?;
        tx.execute(
            "INSERT INTO benchmarks(job,data) VALUES (?1,?2)",
            params![job, serde_json::to_string(value)?],
        )?;
        tx.execute("DELETE FROM benchmarks WHERE job NOT IN (SELECT job FROM benchmarks ORDER BY job DESC LIMIT 100)", [])?;
        tx.commit()?;
        Ok(())
    }

    pub fn benchmarks(&self) -> Result<Vec<Benchmark>> {
        let mut statement = self
            .0
            .prepare("SELECT data FROM benchmarks ORDER BY job DESC LIMIT 20")?;
        Ok(statement
            .query_map([], |row| parse(row.get(0)?))?
            .collect::<rusqlite::Result<_>>()?)
    }

    pub fn backup(&self, path: &Path) -> Result<()> {
        use std::os::unix::fs::OpenOptionsExt;

        std::fs::OpenOptions::new()
            .write(true)
            .create_new(true)
            .mode(0o600)
            .open(path)?;
        let result = self.0.backup(
            rusqlite::MAIN_DB,
            path,
            None::<fn(rusqlite::backup::Progress)>,
        );
        if result.is_err() {
            let _ = std::fs::remove_file(path);
        }
        result.map_err(Into::into)
    }
}

fn read_job(row: &rusqlite::Row<'_>) -> rusqlite::Result<Job> {
    Ok(Job {
        id: row.get(0)?,
        action: parse(row.get(1)?)?,
        phase: row.get(2)?,
        error: row.get(3)?,
        created: row.get(4)?,
        updated: row.get(5)?,
        cancel: row.get(6)?,
    })
}

fn mark_ready(db: &Connection, profile: &str) -> Result<()> {
    db.execute(
        "UPDATE deployment SET active=?1, desired=?1,
            previous_good=CASE WHEN last_good IS NOT ?1 THEN last_good ELSE previous_good END,
            last_good=?1, last_failure=NULL, switch_fenced=0 WHERE singleton=1",
        [profile],
    )?;
    Ok(())
}

fn prune_jobs(tx: &Transaction<'_>) -> Result<()> {
    tx.execute(
        "DELETE FROM jobs WHERE id < (SELECT COALESCE(MAX(id),0)-4096 FROM jobs)
        AND phase IN ('succeeded','failed','cancelled') AND updated < ?1",
        [now() - 86_400],
    )?;
    Ok(())
}

fn audit(tx: &Transaction<'_>, role: &str, event: &str, job: Option<i64>) -> rusqlite::Result<()> {
    tx.execute(
        "INSERT INTO audit(timestamp,role,event,job) VALUES (?1,?2,?3,?4)",
        params![now(), role, event, job],
    )?;
    tx.execute(
        "DELETE FROM audit WHERE id < (SELECT COALESCE(MAX(id),0)-4096 FROM audit)",
        [],
    )?;
    Ok(())
}

pub enum Enqueue {
    Accepted(i64),
    Conflict,
    Full,
}
