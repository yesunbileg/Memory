use crate::docs::error::{DocsDiagnostic, DocsErrorCode, DocsWebError, Result};
use crate::docs::transport::{DocsTransport, OperationOutput, parse_driver_result};
use serde_json::{Value, json};
use std::fs::{self, OpenOptions};
use std::io::{BufRead, BufReader, Read, Write};
use std::os::unix::fs::{DirBuilderExt, OpenOptionsExt};
use std::path::PathBuf;
use std::process::{Child, ChildStdin, ChildStdout, Command, Stdio};
use std::sync::mpsc;
use std::thread;
use std::time::{Duration, SystemTime, UNIX_EPOCH};

pub const BACKGROUND_SESSION: &str = "background";
const STARTUP_TIMEOUT: Duration = Duration::from_secs(20);
const OPERATION_TIMEOUT: Duration = Duration::from_secs(75);
const SHUTDOWN_TIMEOUT: Duration = Duration::from_secs(4);

pub struct BackgroundDocsTransport {
    pub storage: PathBuf,
    pub node_bin: PathBuf,
    pub playwright_pkg: PathBuf,
    pub brave_bin: PathBuf,
    pub worker_cjs: PathBuf,
    pub driver_js: PathBuf,
    worker: Option<WorkerProcess>,
}

struct WorkerProcess {
    child: Child,
    stdin: ChildStdin,
    lines_rx: mpsc::Receiver<std::io::Result<Option<String>>>,
}

impl WorkerProcess {
    fn spawn(
        node_bin: &PathBuf,
        worker_cjs: &PathBuf,
        playwright_pkg: &PathBuf,
        brave_bin: &PathBuf,
        storage: &PathBuf,
    ) -> Result<Self> {
        if !storage.is_file() {
            return Err(DocsWebError::new(DocsErrorCode::DocsWebAuthRequired).not_sent());
        }
        if !node_bin.is_file() || !worker_cjs.is_file() || !brave_bin.is_file() {
            return Err(DocsWebError::new(DocsErrorCode::DocsWebUnavailable)
                .not_sent()
                .with_diagnostic(Some(DocsDiagnostic::WorkerUnavailable)));
        }

        let mut child = Command::new(node_bin)
            .arg(worker_cjs)
            .arg(playwright_pkg)
            .arg(brave_bin)
            .arg(storage)
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::null())
            .spawn()
            .map_err(|_| {
                DocsWebError::new(DocsErrorCode::DocsWebUnavailable)
                    .not_sent()
                    .with_diagnostic(Some(DocsDiagnostic::WorkerUnavailable))
            })?;

        let stdin = child.stdin.take().ok_or_else(|| {
            DocsWebError::new(DocsErrorCode::DocsWebUnavailable)
                .not_sent()
                .with_diagnostic(Some(DocsDiagnostic::WorkerUnavailable))
        })?;
        let stdout: ChildStdout = child.stdout.take().ok_or_else(|| {
            DocsWebError::new(DocsErrorCode::DocsWebUnavailable)
                .not_sent()
                .with_diagnostic(Some(DocsDiagnostic::WorkerUnavailable))
        })?;

        let (tx, lines_rx) = mpsc::channel();
        thread::spawn(move || {
            let mut reader = BufReader::new(stdout);
            loop {
                let mut line = String::new();
                match reader.read_line(&mut line) {
                    Ok(0) => {
                        let _ = tx.send(Ok(None));
                        break;
                    }
                    Ok(_) => {
                        if tx.send(Ok(Some(line))).is_err() {
                            break;
                        }
                    }
                    Err(e) => {
                        let _ = tx.send(Err(e));
                        break;
                    }
                }
            }
        });

        let proc = Self {
            child,
            stdin,
            lines_rx,
        };

        let ready = match proc.lines_rx.recv_timeout(STARTUP_TIMEOUT) {
            Ok(Ok(Some(line))) => line,
            _ => String::new(),
        };
        if ready != "ready\n" {
            proc.close();
            let code = if ready == "auth_required\n" {
                DocsErrorCode::DocsWebAuthRequired
            } else {
                DocsErrorCode::DocsWebUnavailable
            };
            return Err(DocsWebError::new(code)
                .not_sent()
                .with_diagnostic(Some(DocsDiagnostic::WorkerUnavailable)));
        }

        Ok(proc)
    }

    fn is_alive(&mut self) -> bool {
        matches!(self.child.try_wait(), Ok(None))
    }

    fn close(mut self) {
        drop(self.stdin);
        let start = SystemTime::now();
        while start.elapsed().unwrap_or(SHUTDOWN_TIMEOUT) < SHUTDOWN_TIMEOUT {
            if let Ok(Some(_)) = self.child.try_wait() {
                return;
            }
            thread::sleep(Duration::from_millis(25));
        }
        let _ = self.child.kill();
        let _ = self.child.wait();
    }
}

impl BackgroundDocsTransport {
    pub fn new(
        storage: PathBuf,
        node_bin: PathBuf,
        playwright_pkg: PathBuf,
        brave_bin: PathBuf,
        worker_cjs: PathBuf,
        driver_js: PathBuf,
    ) -> Self {
        Self {
            storage,
            node_bin,
            playwright_pkg,
            brave_bin,
            worker_cjs,
            driver_js,
            worker: None,
        }
    }

    fn ensure_worker(&mut self) -> Result<&mut WorkerProcess> {
        let alive = self.worker.as_mut().is_some_and(WorkerProcess::is_alive);
        if !alive {
            if let Some(old) = self.worker.take() {
                old.close();
            }
            let spawned = WorkerProcess::spawn(
                &self.node_bin,
                &self.worker_cjs,
                &self.playwright_pkg,
                &self.brave_bin,
                &self.storage,
            )?;
            self.worker = Some(spawned);
        }
        Ok(self.worker.as_mut().expect("worker initialized"))
    }

    fn close_worker(&mut self) {
        if let Some(worker) = self.worker.take() {
            worker.close();
        }
    }

    fn run_script(&mut self, op_file: &PathBuf) -> Result<(String, i32)> {
        let worker = self.ensure_worker()?;
        let line = format!("{}\n", op_file.display());
        if worker.stdin.write_all(line.as_bytes()).is_err() || worker.stdin.flush().is_err() {
            self.close_worker();
            return Err(DocsWebError::new(DocsErrorCode::DocsWebUncertain)
                .with_diagnostic(Some(DocsDiagnostic::SaveBridgeFailed)));
        }
        match worker.lines_rx.recv_timeout(OPERATION_TIMEOUT) {
            Ok(Ok(Some(output))) if !output.is_empty() => Ok((output, 0)),
            Ok(_) => {
                self.close_worker();
                Err(DocsWebError::new(DocsErrorCode::DocsWebUncertain)
                    .with_diagnostic(Some(DocsDiagnostic::SaveBridgeFailed)))
            }
            Err(mpsc::RecvTimeoutError::Timeout) => {
                self.close_worker();
                Err(DocsWebError::new(DocsErrorCode::DocsWebUncertain)
                    .with_diagnostic(Some(DocsDiagnostic::WorkerReplyTimeout)))
            }
            Err(mpsc::RecvTimeoutError::Disconnected) => {
                self.close_worker();
                Err(DocsWebError::new(DocsErrorCode::DocsWebUncertain)
                    .with_diagnostic(Some(DocsDiagnostic::SaveBridgeFailed)))
            }
        }
    }
}

impl Drop for BackgroundDocsTransport {
    fn drop(&mut self) {
        self.close_worker();
    }
}

struct TempOpDir {
    path: PathBuf,
}

impl TempOpDir {
    fn new() -> Result<Self> {
        let nanos = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map(|d| d.as_nanos())
            .unwrap_or(0);
        let pid = std::process::id();
        let path = std::env::temp_dir().join(format!("ai-memory-docs-web-{pid}-{nanos}"));
        fs::DirBuilder::new()
            .mode(0o700)
            .create(&path)
            .map_err(|_| DocsWebError::new(DocsErrorCode::DocsWebUncertain))?;
        Ok(Self { path })
    }
}

impl Drop for TempOpDir {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.path);
    }
}

impl DocsTransport for BackgroundDocsTransport {
    fn operation(&mut self, action: &str, mut payload: Value) -> Result<OperationOutput> {
        let dir = TempOpDir::new()?;
        let op_file = dir.path.join("operation.js");
        let content_file = dir.path.join("repair.txt");

        let obj = payload
            .as_object_mut()
            .ok_or_else(|| DocsWebError::new(DocsErrorCode::DocsWebUncertain))?;
        obj.insert("action".to_owned(), json!(action));
        if action == "read_repair_base" {
            obj.insert(
                "output".to_owned(),
                json!(content_file.to_string_lossy().into_owned()),
            );
        }

        let driver_code = fs::read_to_string(&self.driver_js).map_err(|_| {
            DocsWebError::new(DocsErrorCode::DocsWebUnavailable)
                .not_sent()
                .with_diagnostic(Some(DocsDiagnostic::WorkerUnavailable))
        })?;

        {
            let mut f = OpenOptions::new()
                .write(true)
                .create_new(true)
                .mode(0o600)
                .open(&op_file)
                .map_err(|_| DocsWebError::new(DocsErrorCode::DocsWebUncertain))?;
            let header = format!(
                "const input = {};\n",
                serde_json::to_string(&payload)
                    .map_err(|_| DocsWebError::new(DocsErrorCode::DocsWebUncertain))?
            );
            f.write_all(header.as_bytes())
                .and_then(|_| f.write_all(driver_code.as_bytes()))
                .map_err(|_| DocsWebError::new(DocsErrorCode::DocsWebUncertain))?;
        }

        let (output, status) = self.run_script(&op_file)?;
        let content = if action == "read_repair_base" && content_file.is_file() {
            let mut buf = String::new();
            fs::File::open(&content_file)
                .and_then(|mut f| f.read_to_string(&mut buf))
                .map_err(|_| DocsWebError::new(DocsErrorCode::DocsWebUncertain))?;
            Some(buf)
        } else {
            None
        };

        let result = parse_driver_result(action, &output, status)?;
        Ok(OperationOutput { result, content })
    }

    fn release(&mut self) -> Result<Value> {
        self.close_worker();
        Ok(json!({"status": "released", "pending": 0}))
    }
}

/// Probe the existing Docs landing page without publishing or creating a file.
pub fn require_docs_ready(client: &mut dyn DocsTransport) -> Result<()> {
    let result = client.call("ping", json!({}))?;
    if result.get("status").and_then(Value::as_str) != Some("ready") {
        let _ = client.release();
        return Err(DocsWebError::new(DocsErrorCode::DocsWebUnavailable));
    }
    let _ = client.release();
    Ok(())
}

/// Report Docs readiness independently from the verified NotebookLM login.
pub fn probe_docs_login(client: &mut dyn DocsTransport) -> Value {
    match require_docs_ready(client) {
        Ok(()) => json!({"ready": true}),
        Err(err) => {
            let code = if err.code == DocsErrorCode::DocsWebAuthRequired {
                "docs_web_auth_required"
            } else {
                "docs_web_unavailable"
            };
            json!({"ready": false, "code": code})
        }
    }
}
