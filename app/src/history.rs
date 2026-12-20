use std::fs;
use std::path::{Component, Path, PathBuf};
use std::sync::{Arc, Mutex};

use anyhow::bail;
use chrono::Utc;
use image::imageops::FilterType;
use rusqlite::{params, Connection, OptionalExtension};
use serde::{Deserialize, Serialize};

const THUMB_WIDTH: u32 = 320;
pub const INTERRUPTED_RESULT: &str = "Seadive was closed before this task finished.";

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct TaskSummary {
    pub id: i64,
    pub started_at: String,
    pub task: String,
    pub mode: String,
    pub model: String,
    pub result: String,
    pub status: String,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct StepRecord {
    pub task_id: i64,
    pub n: u32,
    pub kind: String,
    pub detail: String,
    pub status: String,
    pub thumb_path: Option<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct TaskDetail {
    pub summary: TaskSummary,
    pub steps: Vec<StepRecord>,
}

#[derive(Clone)]
pub struct HistoryStore {
    conn: Arc<Mutex<Connection>>,
    thumbs_dir: PathBuf,
}

impl std::fmt::Debug for HistoryStore {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("HistoryStore")
            .field("thumbs_dir", &self.thumbs_dir)
            .finish()
    }
}

impl HistoryStore {
    pub fn open(base_dir: &Path) -> anyhow::Result<Self> {
        fs::create_dir_all(base_dir)?;
        let thumbs_dir = base_dir.join("thumbs");
        fs::create_dir_all(&thumbs_dir)?;
        let db_path = base_dir.join("history.sqlite");

        let conn = Connection::open(&db_path)?;
        conn.execute_batch(
            "PRAGMA journal_mode = WAL;
             PRAGMA busy_timeout = 5000;
             PRAGMA foreign_keys = ON;
             CREATE TABLE IF NOT EXISTS tasks (
                id INTEGER PRIMARY KEY AUTOINCREMENT,
                started_at TEXT NOT NULL,
                task TEXT NOT NULL,
                mode TEXT NOT NULL,
                model TEXT NOT NULL,
                result TEXT NOT NULL DEFAULT '',
                status TEXT NOT NULL DEFAULT 'running'
             );
             CREATE TABLE IF NOT EXISTS steps (
                id INTEGER PRIMARY KEY AUTOINCREMENT,
                task_id INTEGER NOT NULL REFERENCES tasks(id) ON DELETE CASCADE,
                n INTEGER NOT NULL,
                kind TEXT NOT NULL,
                detail TEXT NOT NULL,
                status TEXT NOT NULL,
                thumb_path TEXT
             );
             CREATE INDEX IF NOT EXISTS idx_steps_task_id ON steps(task_id, n);",
        )?;

        Ok(Self {
            conn: Arc::new(Mutex::new(conn)),
            thumbs_dir,
        })
    }

    pub fn thumbs_dir(&self) -> &Path {
        &self.thumbs_dir
    }

    /// Validates a bare thumbnail filename (e.g. `task_1_turn_1.jpg`) and resolves it to
    /// a canonical regular non-symlink `.jpg` file strictly inside `thumbs_dir`.
    pub fn resolve_thumbnail_path(&self, filename: &str) -> anyhow::Result<PathBuf> {
        let trimmed = filename.trim();
        if trimmed.is_empty()
            || trimmed.contains('/')
            || trimmed.contains('\\')
            || trimmed.contains("..")
            || trimmed.contains('\0')
        {
            bail!("Invalid thumbnail filename");
        }
        if !trimmed.ends_with(".jpg") {
            bail!("Thumbnail must be a .jpg file");
        }
        if !trimmed
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || matches!(c, '_' | '-' | '.'))
        {
            bail!("Thumbnail filename contains disallowed characters");
        }

        let rel = Path::new(trimmed);
        let mut comps = rel.components();
        match (comps.next(), comps.next()) {
            (Some(Component::Normal(_)), None) => {}
            _ => bail!("Thumbnail must be a bare filename"),
        }

        let candidate = self.thumbs_dir.join(rel);
        let meta = fs::symlink_metadata(&candidate)?;
        if !meta.file_type().is_file() {
            bail!("Thumbnail must be a regular non-symlink file");
        }

        let canonical_dir = fs::canonicalize(&self.thumbs_dir)?;
        let canonical_file = fs::canonicalize(&candidate)?;
        if !canonical_file.starts_with(&canonical_dir) {
            bail!("Thumbnail path escapes thumbs directory");
        }
        if canonical_file.extension().and_then(|e| e.to_str()) != Some("jpg") {
            bail!("Canonical thumbnail must have .jpg extension");
        }
        Ok(canonical_file)
    }

    pub fn create_task(&self, task: &str, model: &str) -> anyhow::Result<i64> {
        let conn = self.conn.lock().expect("history db lock poisoned");
        let started_at = Utc::now().to_rfc3339();
        conn.execute(
            "INSERT INTO tasks (started_at, task, mode, model, result, status)
             VALUES (?1, ?2, 'act', ?3, '', 'running')",
            params![started_at, task, model],
        )?;
        Ok(conn.last_insert_rowid())
    }

    pub fn finish_task(&self, task_id: i64, status: &str, result: &str) -> anyhow::Result<()> {
        let conn = self.conn.lock().expect("history db lock poisoned");
        conn.execute(
            "UPDATE tasks SET status = ?1, result = ?2 WHERE id = ?3",
            params![status, result, task_id],
        )?;
        Ok(())
    }

    /// Marks every task left in `'running'` status as `'interrupted'`, returning the number of
    /// updated rows. Intended to run on startup to recover tasks abandoned when the app quit.
    pub fn mark_running_tasks_interrupted(&self) -> anyhow::Result<usize> {
        let conn = self.conn.lock().expect("history db lock poisoned");
        let updated = conn.execute(
            "UPDATE tasks SET status = 'interrupted', result = ?1 WHERE status = 'running'",
            params![INTERRUPTED_RESULT],
        )?;
        Ok(updated)
    }

    /// Commit a direct action and its terminal state together, with one WAL sync.
    pub fn finish_direct(
        &self,
        task_id: i64,
        kind: &str,
        detail: &str,
        status: &str,
        message: &str,
    ) -> anyhow::Result<()> {
        let outcome = match status {
            "finished" => "done",
            "failed" => "failed",
            "stopped" => "skipped",
            _ => anyhow::bail!("Invalid direct task outcome"),
        };
        let mut conn = self.conn.lock().expect("history db lock poisoned");
        let tx = conn.transaction()?;
        let updated = tx.execute(
            "UPDATE tasks SET status = ?1, result = ?2 WHERE id = ?3 AND status = 'running'",
            params![status, message, task_id],
        )?;
        anyhow::ensure!(updated == 1, "Direct task no longer running");
        tx.execute(
            "INSERT INTO steps (task_id, n, kind, detail, status) VALUES (?1, 1, ?2, ?3, ?4)",
            params![task_id, kind, detail, outcome],
        )?;
        tx.commit()?;
        Ok(())
    }

    pub fn add_step(
        &self,
        task_id: i64,
        n: u32,
        kind: &str,
        detail: &str,
        status: &str,
        thumb_path: Option<&str>,
    ) -> anyhow::Result<()> {
        let conn = self.conn.lock().expect("history db lock poisoned");
        conn.execute(
            "INSERT INTO steps (task_id, n, kind, detail, status, thumb_path)
             VALUES (?1, ?2, ?3, ?4, ?5, ?6)",
            params![task_id, n, kind, detail, status, thumb_path],
        )?;
        Ok(())
    }

    /// Decodes frame bytes (JPEG or PNG), resizes to 320 px wide (preserving aspect ratio),
    /// saves a JPEG thumbnail inside `thumbs/`, and returns its bare filename.
    pub fn save_thumbnail(
        &self,
        task_id: i64,
        turn: u32,
        image_bytes: &[u8],
    ) -> anyhow::Result<String> {
        let img = image::load_from_memory(image_bytes)?;
        let resized = if img.width() > THUMB_WIDTH {
            let new_h = ((img.height() as u64 * THUMB_WIDTH as u64) / img.width().max(1) as u64)
                .max(1) as u32;
            img.resize_exact(THUMB_WIDTH, new_h, FilterType::Triangle)
        } else {
            img
        };

        let filename = format!("task_{task_id}_turn_{turn}.jpg");
        let full_path = self.thumbs_dir.join(&filename);
        let rgb = resized.to_rgb8();
        let mut out = fs::File::create(&full_path)?;
        let mut encoder = image::codecs::jpeg::JpegEncoder::new_with_quality(&mut out, 78);
        encoder.encode_image(&rgb)?;
        Ok(filename)
    }

    pub fn list_tasks(&self) -> anyhow::Result<Vec<TaskSummary>> {
        let conn = self.conn.lock().expect("history db lock poisoned");
        let mut stmt = conn.prepare(
            "SELECT id, started_at, task, mode, model, result, status
             FROM tasks
             ORDER BY id DESC",
        )?;
        let rows = stmt.query_map([], |row| {
            Ok(TaskSummary {
                id: row.get(0)?,
                started_at: row.get(1)?,
                task: row.get(2)?,
                mode: row.get(3)?,
                model: row.get(4)?,
                result: row.get(5)?,
                status: row.get(6)?,
            })
        })?;
        let mut out = Vec::new();
        for row in rows {
            out.push(row?);
        }
        Ok(out)
    }

    pub fn get_task(&self, id: i64) -> anyhow::Result<Option<TaskDetail>> {
        let conn = self.conn.lock().expect("history db lock poisoned");
        let summary = conn
            .query_row(
                "SELECT id, started_at, task, mode, model, result, status
                 FROM tasks WHERE id = ?1",
                params![id],
                |row| {
                    Ok(TaskSummary {
                        id: row.get(0)?,
                        started_at: row.get(1)?,
                        task: row.get(2)?,
                        mode: row.get(3)?,
                        model: row.get(4)?,
                        result: row.get(5)?,
                        status: row.get(6)?,
                    })
                },
            )
            .optional()?;

        let Some(summary) = summary else {
            return Ok(None);
        };

        let mut stmt = conn.prepare(
            "SELECT task_id, n, kind, detail, status, thumb_path
             FROM steps
             WHERE task_id = ?1
             ORDER BY n ASC, id ASC",
        )?;
        let rows = stmt.query_map(params![id], |row| {
            Ok(StepRecord {
                task_id: row.get(0)?,
                n: row.get(1)?,
                kind: row.get(2)?,
                detail: row.get(3)?,
                status: row.get(4)?,
                thumb_path: row.get(5)?,
            })
        })?;
        let mut steps = Vec::new();
        for row in rows {
            steps.push(row?);
        }

        Ok(Some(TaskDetail { summary, steps }))
    }

    pub fn delete_task(&self, id: i64) -> anyhow::Result<()> {
        let thumb_names: Vec<String> = {
            let conn = self.conn.lock().expect("history db lock poisoned");
            let mut stmt = conn.prepare(
                "SELECT DISTINCT thumb_path FROM steps WHERE task_id = ?1 AND thumb_path IS NOT NULL",
            )?;
            let names: Vec<String> = stmt
                .query_map(params![id], |row| row.get(0))?
                .filter_map(Result::ok)
                .collect();
            drop(stmt);
            conn.execute("DELETE FROM tasks WHERE id = ?1", params![id])?;
            names
        };

        for name in thumb_names {
            if let Ok(resolved) = self.resolve_thumbnail_path(&name) {
                let _ = fs::remove_file(resolved);
            }
        }
        Ok(())
    }

    pub fn clear_history(&self) -> anyhow::Result<()> {
        {
            let conn = self.conn.lock().expect("history db lock poisoned");
            conn.execute("DELETE FROM steps", [])?;
            conn.execute("DELETE FROM tasks", [])?;
        }

        if let Ok(entries) = fs::read_dir(&self.thumbs_dir) {
            for entry in entries.flatten() {
                if let Some(name) = entry.file_name().to_str() {
                    if let Ok(resolved) = self.resolve_thumbnail_path(name) {
                        let _ = fs::remove_file(resolved);
                    }
                }
            }
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::Cursor;
    use tempfile::TempDir;

    fn sample_jpeg(width: u32, height: u32) -> Vec<u8> {
        let img = image::RgbImage::from_pixel(width, height, image::Rgb([40, 80, 140]));
        let mut buf = Cursor::new(Vec::new());
        let mut encoder = image::codecs::jpeg::JpegEncoder::new_with_quality(&mut buf, 70);
        encoder.encode_image(&img).expect("encode jpeg");
        buf.into_inner()
    }

    #[test]
    fn history_crud_and_thumbnails() {
        let dir = TempDir::new().expect("temp dir");
        let store = HistoryStore::open(dir.path()).expect("open history");

        let t1 = store
            .create_task("Open Safari", "claude-haiku-5-5")
            .expect("create task 1");
        let jpeg = sample_jpeg(640, 400);
        let thumb_name = store.save_thumbnail(t1, 1, &jpeg).expect("save thumbnail");
        assert_eq!(thumb_name, format!("task_{t1}_turn_1.jpg"));

        let thumb_full = store
            .resolve_thumbnail_path(&thumb_name)
            .expect("resolve valid thumbnail");
        assert!(thumb_full.exists());

        let decoded = image::open(&thumb_full).expect("open saved jpg");
        assert_eq!(decoded.width(), 320);
        assert_eq!(decoded.height(), 200);

        store
            .add_step(t1, 1, "open", "Open Safari", "done", Some(&thumb_name))
            .expect("add step");
        store
            .finish_task(t1, "finished", "Opened Safari")
            .expect("finish task 1");

        let t2 = store
            .create_task("Check mail", "claude-opus-5-5")
            .expect("create task 2");
        store
            .finish_task(t2, "stopped", "Stopped by user")
            .expect("finish task 2");

        let tasks = store.list_tasks().expect("list tasks");
        assert_eq!(tasks.len(), 2);
        assert_eq!(tasks[0].id, t2);
        assert_eq!(tasks[1].id, t1);
        assert_eq!(tasks[1].mode, "act");
        assert_eq!(tasks[1].model, "claude-haiku-5-5");

        let detail = store.get_task(t1).expect("get task").expect("exists");
        assert_eq!(detail.summary.result, "Opened Safari");
        assert_eq!(detail.steps.len(), 1);
        assert_eq!(
            detail.steps[0].thumb_path.as_deref(),
            Some(thumb_name.as_str())
        );

        store.delete_task(t1).expect("delete task 1");
        assert!(store.get_task(t1).expect("get deleted").is_none());
        assert!(!thumb_full.exists());

        store.clear_history().expect("clear history");
        assert!(store.list_tasks().expect("list empty").is_empty());
    }

    #[test]
    fn thumbnail_path_rejects_traversal_and_symlinks() {
        let dir = TempDir::new().expect("temp dir");
        let store = HistoryStore::open(dir.path()).expect("open history");

        // Create an outside file and a symlink inside thumbs pointing to it.
        let outside = dir.path().join("secret.jpg");
        fs::write(&outside, b"not a thumb").expect("write outside");
        let symlink_path = store.thumbs_dir().join("evil.jpg");
        #[cfg(unix)]
        std::os::unix::fs::symlink(&outside, &symlink_path).expect("create symlink");

        assert!(store.resolve_thumbnail_path("../secret.jpg").is_err());
        assert!(store.resolve_thumbnail_path("/etc/passwd").is_err());
        assert!(store.resolve_thumbnail_path("sub/file.jpg").is_err());
        assert!(store.resolve_thumbnail_path("task_1_turn_1.png").is_err());
        assert!(store.resolve_thumbnail_path("").is_err());
        #[cfg(unix)]
        assert!(store.resolve_thumbnail_path("evil.jpg").is_err());
    }

    #[test]
    fn mark_running_tasks_interrupted_updates_only_running_rows() {
        let dir = TempDir::new().expect("temp dir");
        let store = HistoryStore::open(dir.path()).expect("open history");

        let running_1 = store
            .create_task("Open Safari", "claude-haiku-5-5")
            .expect("create running 1");
        let finished = store
            .create_task("Check mail", "claude-sonnet-5-5")
            .expect("create finished");
        store
            .finish_task(finished, "finished", "All done")
            .expect("finish task");
        let running_2 = store
            .create_task("Draft note", "claude-opus-5-5")
            .expect("create running 2");
        let failed = store
            .create_task("Bad task", "claude-opus-5-5")
            .expect("create failed");
        store
            .finish_task(failed, "failed", "Some error")
            .expect("fail task");

        let count = store
            .mark_running_tasks_interrupted()
            .expect("mark interrupted");
        assert_eq!(count, 2);

        let r1 = store.get_task(running_1).unwrap().unwrap().summary;
        assert_eq!(r1.status, "interrupted");
        assert_eq!(r1.result, "Seadive was closed before this task finished.");

        let r2 = store.get_task(running_2).unwrap().unwrap().summary;
        assert_eq!(r2.status, "interrupted");
        assert_eq!(r2.result, "Seadive was closed before this task finished.");

        let fin = store.get_task(finished).unwrap().unwrap().summary;
        assert_eq!(fin.status, "finished");
        assert_eq!(fin.result, "All done");

        let fl = store.get_task(failed).unwrap().unwrap().summary;
        assert_eq!(fl.status, "failed");
        assert_eq!(fl.result, "Some error");

        // Second call is a no-op.
        assert_eq!(store.mark_running_tasks_interrupted().unwrap(), 0);
    }
}
