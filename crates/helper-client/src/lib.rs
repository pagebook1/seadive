use std::collections::HashMap;
use std::ffi::{OsStr, OsString};
use std::path::{Path, PathBuf};
use std::process::Stdio;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex as StdMutex};
use std::time::Duration;

use anyhow::{anyhow, bail, Context, Result};
use serde_json::{Map, Value};
use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};
use tokio::process::{Child, ChildStdin, Command};
use tokio::sync::{oneshot, Mutex};
use tokio::task::JoinHandle;
use tokio::time::timeout;

/// Maximum time to wait for a newly spawned helper to print its ready line.
pub const READY_TIMEOUT: Duration = Duration::from_secs(5);

struct PendingState {
    alive: bool,
    map: HashMap<u64, oneshot::Sender<Result<Value>>>,
}

struct PendingGuard {
    id: u64,
    pending: Arc<StdMutex<PendingState>>,
}

impl Drop for PendingGuard {
    fn drop(&mut self) {
        if let Ok(mut state) = self.pending.lock() {
            state.map.remove(&self.id);
        }
    }
}

struct RunningChild {
    _child: Child,
    stdin: Arc<Mutex<ChildStdin>>,
    pending: Arc<StdMutex<PendingState>>,
    reader_task: JoinHandle<()>,
}

impl Drop for RunningChild {
    fn drop(&mut self) {
        if let Ok(mut state) = self.pending.lock() {
            state.alive = false;
        }
        self.reader_task.abort();
    }
}

/// Manages a long-lived Updraft helper child process talking newline-delimited JSON
/// over stdin/stdout (see `docs/HELPER_PROTOCOL.md`).
pub struct HelperProcess {
    path: PathBuf,
    args: Vec<OsString>,
    next_id: AtomicU64,
    state: Mutex<Arc<RunningChild>>,
}

impl HelperProcess {
    /// Spawn a helper binary with `args` and wait up to 5 seconds for its ready line.
    ///
    /// Returns an error if the helper times out, exits before printing a ready line,
    /// or prints `{"ready":false,"error":"..."}` (carrying the helper's error message).
    pub async fn spawn<P, I, S>(path: P, args: I) -> Result<Self>
    where
        P: AsRef<Path>,
        I: IntoIterator<Item = S>,
        S: AsRef<OsStr>,
    {
        let path = path.as_ref().to_path_buf();
        let args: Vec<OsString> = args
            .into_iter()
            .map(|a| a.as_ref().to_os_string())
            .collect();

        let child = spawn_child(&path, &args).await?;
        Ok(Self {
            path,
            args,
            next_id: AtomicU64::new(1),
            state: Mutex::new(Arc::new(child)),
        })
    }

    /// Send a JSON request `{"id": <u64>, "op": op, ...fields}` and await the matching response.
    ///
    /// Returns the full JSON response object when `ok: true`, or `Err` with the helper's
    /// error message when `ok: false`. If the helper process died, restarts it once and
    /// retries the request.
    pub async fn request(&self, op: &str, fields: Value, req_timeout: Duration) -> Result<Value> {
        let extra_fields = match fields {
            Value::Object(map) => map,
            Value::Null => Map::new(),
            _ => bail!("helper request fields must be a JSON object or null"),
        };

        let mut restarted = false;

        loop {
            let child = {
                let mut guard = self.state.lock().await;
                let alive = guard
                    .pending
                    .lock()
                    .unwrap_or_else(|e| e.into_inner())
                    .alive;
                if !alive {
                    if restarted {
                        bail!("helper process died after restart");
                    }
                    let fresh = spawn_child(&self.path, &self.args).await?;
                    *guard = Arc::new(fresh);
                    restarted = true;
                }
                Arc::clone(&guard)
            };

            match self.send_once(&child, op, &extra_fields, req_timeout).await {
                Ok(val) => return Ok(val),
                Err(SendError::Other(err)) => return Err(err),
                Err(SendError::ChildDied(err)) => {
                    if restarted {
                        return Err(err);
                    }
                    let mut guard = self.state.lock().await;
                    if Arc::ptr_eq(&guard, &child) {
                        let fresh = spawn_child(&self.path, &self.args).await?;
                        *guard = Arc::new(fresh);
                    }
                    restarted = true;
                }
            }
        }
    }

    async fn send_once(
        &self,
        child: &RunningChild,
        op: &str,
        extra_fields: &Map<String, Value>,
        req_timeout: Duration,
    ) -> std::result::Result<Value, SendError> {
        let id = self.next_id.fetch_add(1, Ordering::Relaxed);

        let mut payload = extra_fields.clone();
        payload.insert("id".to_string(), Value::from(id));
        payload.insert("op".to_string(), Value::from(op));

        let mut line = serde_json::to_string(&Value::Object(payload))
            .map_err(|e| SendError::Other(anyhow!("failed to serialize helper request: {e}")))?;
        line.push('\n');

        let work = async {
            let rx = {
                let mut state = child.pending.lock().unwrap_or_else(|e| e.into_inner());
                if !state.alive {
                    return Err(SendError::ChildDied(anyhow!("helper process exited")));
                }
                let (tx, rx) = oneshot::channel();
                state.map.insert(id, tx);
                rx
            };
            let _guard = PendingGuard {
                id,
                pending: Arc::clone(&child.pending),
            };

            let write_res = {
                let mut stdin = child.stdin.lock().await;
                match stdin.write_all(line.as_bytes()).await {
                    Ok(()) => stdin.flush().await,
                    Err(e) => Err(e),
                }
            };

            if let Err(err) = write_res {
                let mut state = child.pending.lock().unwrap_or_else(|e| e.into_inner());
                state.alive = false;
                return Err(SendError::ChildDied(anyhow!(
                    "failed to write request `{op}` to helper stdin: {err}"
                )));
            }

            match rx.await {
                Ok(Ok(val)) => match val.get("ok").and_then(Value::as_bool) {
                    Some(true) => Ok(val),
                    Some(false) => {
                        let msg = val
                            .get("error")
                            .and_then(Value::as_str)
                            .unwrap_or("helper returned ok:false");
                        Err(SendError::Other(anyhow!("{msg}")))
                    }
                    None => Err(SendError::Other(anyhow!(
                        "helper response for `{op}` missing boolean `ok` field"
                    ))),
                },
                Ok(Err(err)) => Err(SendError::ChildDied(err)),
                Err(_) => Err(SendError::ChildDied(anyhow!(
                    "helper process closed while waiting for `{op}`"
                ))),
            }
        };

        match timeout(req_timeout, work).await {
            Ok(res) => res,
            Err(_) => Err(SendError::Other(anyhow!(
                "helper request `{op}` timed out after {} ms",
                req_timeout.as_millis()
            ))),
        }
    }

    #[cfg(test)]
    async fn pending_len(&self) -> usize {
        let guard = self.state.lock().await;
        let len = guard
            .pending
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .map
            .len();
        len
    }
}

enum SendError {
    ChildDied(anyhow::Error),
    Other(anyhow::Error),
}

async fn spawn_child(path: &Path, args: &[OsString]) -> Result<RunningChild> {
    let mut cmd = Command::new(path);
    cmd.args(args)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::inherit())
        .kill_on_drop(true);

    let mut child = cmd
        .spawn()
        .with_context(|| format!("failed to spawn helper `{}`", path.display()))?;

    let stdin = child
        .stdin
        .take()
        .ok_or_else(|| anyhow!("failed to capture helper stdin"))?;
    let stdout = child
        .stdout
        .take()
        .ok_or_else(|| anyhow!("failed to capture helper stdout"))?;

    let mut reader = BufReader::new(stdout);
    let mut ready_line = String::new();

    let n = timeout(READY_TIMEOUT, reader.read_line(&mut ready_line))
        .await
        .map_err(|_| {
            anyhow!(
                "helper `{}` timed out waiting for ready line",
                path.display()
            )
        })?
        .with_context(|| format!("failed to read ready line from `{}`", path.display()))?;

    if n == 0 {
        bail!(
            "helper `{}` exited before sending ready line",
            path.display()
        );
    }

    let ready_val: Value = serde_json::from_str(ready_line.trim()).with_context(|| {
        format!(
            "invalid JSON in ready line from `{}`: {}",
            path.display(),
            ready_line.trim()
        )
    })?;

    match ready_val.get("ready").and_then(Value::as_bool) {
        Some(true) => {}
        Some(false) => {
            let msg = ready_val
                .get("error")
                .and_then(Value::as_str)
                .unwrap_or("helper reported ready:false");
            bail!("{msg}");
        }
        None => {
            bail!(
                "helper `{}` ready line missing boolean `ready` field",
                path.display()
            );
        }
    }

    let pending = Arc::new(StdMutex::new(PendingState {
        alive: true,
        map: HashMap::new(),
    }));

    let reader_pending = Arc::clone(&pending);
    let reader_task = tokio::spawn(async move {
        let mut line = String::new();
        loop {
            line.clear();
            match reader.read_line(&mut line).await {
                Ok(0) => break,
                Ok(_) => {
                    let trimmed = line.trim();
                    if trimmed.is_empty() {
                        continue;
                    }
                    match serde_json::from_str::<Value>(trimmed) {
                        Ok(val) => {
                            if let Some(id) = val.get("id").and_then(Value::as_u64) {
                                let tx = {
                                    let mut state =
                                        reader_pending.lock().unwrap_or_else(|e| e.into_inner());
                                    state.map.remove(&id)
                                };
                                if let Some(tx) = tx {
                                    let _ = tx.send(Ok(val));
                                }
                            } else {
                                tracing::warn!("helper response missing numeric `id`: {trimmed}");
                            }
                        }
                        Err(err) => {
                            tracing::warn!("invalid JSON from helper stdout: {err}: {trimmed}");
                        }
                    }
                }
                Err(err) => {
                    tracing::warn!("error reading helper stdout: {err}");
                    break;
                }
            }
        }

        let mut state = reader_pending.lock().unwrap_or_else(|e| e.into_inner());
        state.alive = false;
        for (_, tx) in state.map.drain() {
            let _ = tx.send(Err(anyhow!("helper process exited")));
        }
    });

    Ok(RunningChild {
        _child: child,
        stdin: Arc::new(Mutex::new(stdin)),
        pending,
        reader_task,
    })
}

/// Resolve a helper binary by `name`.
///
/// Checks next to the current executable first (app bundle layout), then
/// `helper/.build/release/<name>` relative to the current directory or workspace root.
pub fn find_helper(name: &str) -> Option<PathBuf> {
    if let Ok(exe) = std::env::current_exe() {
        if let Some(dir) = exe.parent() {
            let sibling = dir.join(name);
            if sibling.is_file() {
                return Some(sibling);
            }
        }

        for ancestor in exe.ancestors().skip(1) {
            let candidate = ancestor.join("helper/.build/release").join(name);
            if candidate.is_file() {
                return Some(candidate);
            }
        }
    }

    let cwd_candidate = Path::new("helper/.build/release").join(name);
    if cwd_candidate.is_file() {
        return Some(cwd_candidate);
    }

    if let Some(workspace_root) = Path::new(env!("CARGO_MANIFEST_DIR"))
        .parent()
        .and_then(Path::parent)
    {
        let dev_candidate = workspace_root.join("helper/.build/release").join(name);
        if dev_candidate.is_file() {
            return Some(dev_candidate);
        }
    }

    None
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;
    use std::fs;
    use std::sync::atomic::AtomicUsize;
    use std::time::Instant;

    struct TempFile {
        path: PathBuf,
    }

    impl TempFile {
        fn new(ext: &str, body: &str) -> Self {
            static COUNTER: AtomicUsize = AtomicUsize::new(0);
            let n = COUNTER.fetch_add(1, Ordering::Relaxed);
            let path = std::env::temp_dir().join(format!(
                "updraft_fake_helper_{}_{}.{ext}",
                std::process::id(),
                n
            ));
            fs::write(&path, body).expect("write temp file");
            Self { path }
        }
    }

    impl Drop for TempFile {
        fn drop(&mut self) {
            let _ = fs::remove_file(&self.path);
        }
    }

    #[tokio::test]
    async fn echo_and_out_of_order_id_matching() {
        let script = TempFile::new(
            "py",
            r#"import json, sys, time, threading

print(json.dumps({"ready": True}), flush=True)
lock = threading.Lock()

def handle(req):
    delay = req.get("delay", 0)
    if delay:
        time.sleep(delay)
    op = req.get("op")
    if op == "fail":
        resp = {"id": req["id"], "ok": False, "error": "boom"}
    else:
        resp = {"id": req["id"], "ok": True, "echo": op}
    with lock:
        print(json.dumps(resp), flush=True)

for line in sys.stdin:
    line = line.strip()
    if not line:
        continue
    req = json.loads(line)
    t = threading.Thread(target=handle, args=(req,), daemon=True)
    t.start()
"#,
        );

        let helper = Arc::new(
            HelperProcess::spawn("python3", [&script.path])
                .await
                .expect("spawn fake helper"),
        );

        let h1 = Arc::clone(&helper);
        let h2 = Arc::clone(&helper);

        // Request 1 sleeps briefly so request 2 returns first (out of order).
        let (r1, r2) = tokio::join!(
            h1.request("slow_op", json!({"delay": 0.15}), Duration::from_secs(2)),
            h2.request("fast_op", json!({}), Duration::from_secs(2)),
        );

        let r1 = r1.expect("slow_op ok");
        let r2 = r2.expect("fast_op ok");
        assert_eq!(r1["echo"], "slow_op");
        assert_eq!(r2["echo"], "fast_op");

        // Error response propagates helper error message.
        let err = helper
            .request("fail", json!({}), Duration::from_secs(2))
            .await
            .expect_err("expected ok:false error");
        assert!(err.to_string().contains("boom"), "unexpected error: {err}");
    }

    #[tokio::test]
    async fn ready_false_returns_helper_error() {
        let script = TempFile::new(
            "py",
            r#"import json
print(json.dumps({"ready": False, "error": "Screen Recording permission is off for Updraft."}), flush=True)
"#,
        );

        let err = match HelperProcess::spawn("python3", [&script.path]).await {
            Ok(_) => panic!("expected spawn to fail on ready:false"),
            Err(err) => err,
        };
        assert!(
            err.to_string()
                .contains("Screen Recording permission is off for Updraft."),
            "unexpected error: {err}"
        );
    }

    #[tokio::test]
    async fn ready_line_early_eof_errors() {
        let script = TempFile::new("py", "import sys\nsys.exit(0)\n");

        let err = match HelperProcess::spawn("python3", [&script.path]).await {
            Ok(_) => panic!("expected spawn to fail on early EOF"),
            Err(err) => err,
        };
        assert!(
            err.to_string().contains("exited before sending ready line"),
            "unexpected error: {err}"
        );
    }

    #[tokio::test]
    async fn restarts_once_on_death_and_retries_within_single_request() {
        let counter_file = TempFile::new("txt", "0");
        let script = TempFile::new(
            "py",
            r#"import json, sys

counter_path = sys.argv[1]
with open(counter_path, "r") as f:
    count = int(f.read().strip() or "0") + 1
with open(counter_path, "w") as f:
    f.write(str(count))

print(json.dumps({"ready": True}), flush=True)
for line in sys.stdin:
    line = line.strip()
    if not line:
        continue
    req = json.loads(line)
    op = req.get("op")
    if op == "flaky" and count == 1:
        sys.exit(1)
    if op == "always_die":
        sys.exit(1)
    print(json.dumps({"id": req["id"], "ok": True, "echo": op, "spawn": count}), flush=True)
"#,
        );

        let helper = HelperProcess::spawn("python3", [&script.path, &counter_file.path])
            .await
            .expect("spawn fake helper");

        // Spawn #1 dies on "flaky"; HelperProcess restarts once (spawn #2) and succeeds in the same request.
        let resp = helper
            .request("flaky", json!({}), Duration::from_secs(2))
            .await
            .expect("flaky should succeed after restart");
        assert_eq!(resp["echo"], "flaky");
        assert_eq!(resp["spawn"], 2);
        assert_eq!(fs::read_to_string(&counter_file.path).unwrap().trim(), "2");

        // "always_die" dies on spawn #2, restarts once to spawn #3, dies again, and returns Err.
        let err = helper
            .request("always_die", json!({}), Duration::from_secs(2))
            .await
            .expect_err("always_die should fail after one restart");
        assert!(!err.to_string().is_empty());
        assert_eq!(fs::read_to_string(&counter_file.path).unwrap().trim(), "3");
    }

    #[tokio::test]
    async fn eof_fails_in_flight_request_promptly() {
        let script = TempFile::new(
            "py",
            r#"import json, sys, time

print(json.dumps({"ready": True}), flush=True)
for line in sys.stdin:
    time.sleep(0.05)
    sys.exit(1)
"#,
        );

        let helper = HelperProcess::spawn("python3", [&script.path])
            .await
            .expect("spawn fake helper");

        let start = Instant::now();
        let err = helper
            .request("crash", json!({}), Duration::from_secs(5))
            .await
            .expect_err("expected EOF error");
        let elapsed = start.elapsed();

        assert!(
            elapsed < Duration::from_secs(2),
            "EOF took too long ({elapsed:?}), err: {err}"
        );
        assert_eq!(helper.pending_len().await, 0);
    }

    #[tokio::test]
    async fn request_timeout_cleans_up_pending() {
        let script = TempFile::new(
            "py",
            r#"import json, sys, time

print(json.dumps({"ready": True}), flush=True)
for line in sys.stdin:
    time.sleep(5)
"#,
        );

        let helper = HelperProcess::spawn("python3", [&script.path])
            .await
            .expect("spawn fake helper");

        let err = helper
            .request("hang", json!({}), Duration::from_millis(100))
            .await
            .expect_err("expected timeout");
        assert!(
            err.to_string().contains("timed out"),
            "unexpected error: {err}"
        );
        assert_eq!(helper.pending_len().await, 0);
    }

    #[test]
    fn find_helper_returns_none_for_missing_binary() {
        assert!(find_helper("updraft-definitely-missing-helper-xyz").is_none());
    }
}
