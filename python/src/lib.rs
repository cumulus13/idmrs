// File        : idmrs/python/src/lib.rs
// Author      : Hadi Cahyadi <cumulus13@gmail.com>
// Description : PyO3 bindings. Blocking calls release the GIL.

use idmrs::server::RunningServer;
use idmrs::{DownloadMode, Downloader, SendLinkRequest, ServerOptions};
use pyo3::create_exception;
use pyo3::exceptions::{PyException, PyRuntimeError, PyValueError};
use pyo3::prelude::*;
use pyo3::types::PyDict;
use pythonize::{depythonize, pythonize};
use serde::Serialize;
use std::path::PathBuf;
use std::sync::mpsc::RecvTimeoutError;
use std::sync::{Arc, Mutex, MutexGuard};
use std::time::Duration;

create_exception!(_idmrs, IdmError, PyException, "IDM or agent operation failed.");
create_exception!(_idmrs, AgentError, IdmError, "Agent server error; `code` is the HTTP status or None.");

fn lock<T>(m: &Mutex<T>) -> MutexGuard<'_, T> {
    m.lock().unwrap_or_else(|e| e.into_inner())
}

fn idm_err(e: impl std::fmt::Display) -> PyErr {
    IdmError::new_err(format!("{e:#}"))
}

fn agent_err(py: Python<'_>, e: idmrs::AgentError) -> PyErr {
    let err = AgentError::new_err(e.to_string());
    let _ = err.value(py).setattr("code", e.code);
    err
}

fn to_py(py: Python<'_>, value: &impl Serialize) -> PyResult<Py<PyAny>> {
    pythonize(py, value).map(Bound::unbind).map_err(|e| PyRuntimeError::new_err(e.to_string()))
}

fn duration(seconds: Option<f64>) -> PyResult<Option<Duration>> {
    match seconds {
        None => Ok(None),
        Some(s) if s <= 0.0 => Ok(None),
        Some(s) => Duration::try_from_secs_f64(s).map(Some).map_err(|e| PyValueError::new_err(e.to_string())),
    }
}

/// Run a long blocking call on a helper thread so that Ctrl+C keeps working.
fn interruptible<T: Send + 'static>(py: Python<'_>, work: impl FnOnce() -> T + Send + 'static) -> PyResult<T> {
    let (tx, rx) = std::sync::mpsc::channel();
    std::thread::spawn(move || {
        let _ = tx.send(work());
    });
    let rx = Mutex::new(rx);
    loop {
        match py.detach(|| lock(&rx).recv_timeout(Duration::from_millis(200))) {
            Ok(v) => return Ok(v),
            Err(RecvTimeoutError::Timeout) => py.check_signals()?,
            Err(RecvTimeoutError::Disconnected) => return Err(PyRuntimeError::new_err("worker thread died")),
        }
    }
}

/// Send one link to the local IDM (Windows only).
#[pyfunction]
#[pyo3(signature = (url, *, path=None, output=None, referrer=None, cookie=None, post_data=None, username=None,
                    password=None, user_agent=None, confirm=false, add_only=false))]
#[allow(clippy::too_many_arguments)]
fn send_link(
    py: Python<'_>,
    url: String,
    path: Option<String>,
    output: Option<String>,
    referrer: Option<String>,
    cookie: Option<String>,
    post_data: Option<String>,
    username: Option<String>,
    password: Option<String>,
    user_agent: Option<String>,
    confirm: bool,
    add_only: bool,
) -> PyResult<()> {
    let req = SendLinkRequest {
        link: url,
        path_to_save: path,
        output,
        referrer,
        cookie,
        post_data,
        user: username,
        password,
        user_agent,
        mode: DownloadMode::from_flags(confirm, add_only),
    };
    py.detach(|| idmrs::send_link(&req)).map_err(idm_err)
}

/// Raise IdmError unless local IDM can be used.
#[pyfunction]
fn require_com() -> PyResult<()> {
    idmrs::require_com().map_err(idm_err)
}

#[pyfunction]
fn bring_to_top() {
    idmrs::bring_to_top();
}

/// Set (str) or remove (None) the web panel password stored in `settings_file`.
#[pyfunction]
#[pyo3(signature = (settings_file, password))]
fn set_panel_password(py: Python<'_>, settings_file: PathBuf, password: Option<String>) -> PyResult<()> {
    py.detach(|| idmrs::set_panel_password(&settings_file, password.as_deref())).map_err(idm_err)
}

/// Client for an agent server; works on any OS.
#[pyclass]
struct AgentClient {
    agent: String,
    token: Option<String>,
}

impl AgentClient {
    fn inner(&self) -> idmrs::AgentClient {
        idmrs::AgentClient::new(self.agent.clone(), self.token.clone())
    }

    fn call<T: Send>(
        &self,
        py: Python<'_>,
        f: impl FnOnce(&idmrs::AgentClient) -> Result<T, idmrs::AgentError> + Send,
    ) -> PyResult<T> {
        let client = self.inner();
        py.detach(move || f(&client)).map_err(|e| agent_err(py, e))
    }

    fn submit(
        &self,
        py: Python<'_>,
        urls: &Bound<'_, PyAny>,
        options: Option<&Bound<'_, PyDict>>,
        add: bool,
    ) -> PyResult<Vec<String>> {
        let urls: Vec<String> = match urls.extract::<String>() {
            Ok(one) => vec![one],
            Err(_) => urls.extract()?,
        };
        let mut opts = idmrs::SendOptions::default();
        for (key, value) in options.into_iter().flat_map(|d| d.iter()) {
            if value.is_none() {
                continue;
            }
            let key: String = key.extract()?;
            match key.as_str() {
                "path" => opts.path = Some(value.extract()?),
                "output" => opts.output = Some(value.extract()?),
                "referrer" => opts.referrer = Some(value.extract()?),
                "username" => opts.username = Some(value.extract()?),
                "password" => opts.password = Some(value.extract()?),
                "user_agent" => opts.user_agent = Some(value.extract()?),
                "confirm" => opts.confirm = Some(value.extract()?),
                "add_only" => opts.add_only = Some(value.extract()?),
                "cookie" => opts.cookie = Some(depythonize(&value)?),
                "post_data" => opts.post_data = Some(depythonize(&value)?),
                other => return Err(PyValueError::new_err(format!("unknown option: {other}"))),
            }
        }
        self.call(py, move |c| if add { c.add(&urls, &opts) } else { c.send(&urls, &opts) })
    }
}

#[pymethods]
impl AgentClient {
    #[new]
    #[pyo3(signature = (agent, token=None))]
    fn new(agent: String, token: Option<String>) -> Self {
        Self { agent, token }
    }

    fn health(&self, py: Python<'_>) -> PyResult<Py<PyAny>> {
        let v = self.call(py, |c| c.health())?;
        to_py(py, &v)
    }

    /// Send one URL or a list; returns job ids.
    #[pyo3(signature = (urls, **options))]
    fn send(
        &self,
        py: Python<'_>,
        urls: &Bound<'_, PyAny>,
        options: Option<&Bound<'_, PyDict>>,
    ) -> PyResult<Vec<String>> {
        self.submit(py, urls, options, false)
    }

    /// Like send(), but only add to IDM's queue.
    #[pyo3(signature = (urls, **options))]
    fn add(
        &self,
        py: Python<'_>,
        urls: &Bound<'_, PyAny>,
        options: Option<&Bound<'_, PyDict>>,
    ) -> PyResult<Vec<String>> {
        self.submit(py, urls, options, true)
    }

    fn job(&self, py: Python<'_>, job_id: String) -> PyResult<Py<PyAny>> {
        let v = self.call(py, move |c| c.job(&job_id))?;
        to_py(py, &v)
    }

    fn state(&self, py: Python<'_>, job_id: String) -> PyResult<String> {
        self.call(py, move |c| c.state(&job_id))
    }

    fn jobs(&self, py: Python<'_>) -> PyResult<Py<PyAny>> {
        let v = self.call(py, |c| c.jobs())?;
        to_py(py, &v)
    }

    fn downloads(&self, py: Python<'_>) -> PyResult<Py<PyAny>> {
        let v = self.call(py, |c| c.downloads())?;
        to_py(py, &v)
    }

    fn remove(&self, py: Python<'_>, job_id: String) -> PyResult<()> {
        self.call(py, move |c| c.remove(&job_id)).map(drop)
    }

    fn clear(&self, py: Python<'_>) -> PyResult<u64> {
        self.call(py, |c| c.clear())
    }

    /// Block until the jobs are final (or timeout seconds). Returns {id: view}.
    #[pyo3(signature = (job_ids, timeout=None))]
    fn wait(&self, py: Python<'_>, job_ids: Vec<String>, timeout: Option<f64>) -> PyResult<Py<PyAny>> {
        let (client, timeout) = (self.inner(), duration(timeout)?);
        let result = interruptible(py, move || client.wait(&job_ids, timeout))?;
        to_py(py, &result.map_err(|e| agent_err(py, e))?)
    }
}

/// Tails IDM's log files.
#[pyclass]
struct LogWatcher {
    inner: Arc<idmrs::LogWatcher>,
}

#[pymethods]
impl LogWatcher {
    #[new]
    #[pyo3(signature = (log_dir=None, interval=0.5))]
    fn new(log_dir: Option<PathBuf>, interval: f64) -> Self {
        Self { inner: Arc::new(idmrs::LogWatcher::new(log_dir, interval)) }
    }

    #[getter]
    fn log_dir(&self) -> Option<PathBuf> {
        self.inner.log_dir().map(PathBuf::from)
    }

    fn available(&self) -> bool {
        self.inner.available()
    }

    fn start(&self, py: Python<'_>) -> bool {
        py.detach(|| self.inner.start())
    }

    fn stop(&self, py: Python<'_>) {
        py.detach(|| self.inner.stop())
    }

    fn snapshot(&self, py: Python<'_>) -> PyResult<Py<PyAny>> {
        to_py(py, &self.inner.snapshot())
    }

    #[pyo3(signature = (url, since=None))]
    fn find(&self, py: Python<'_>, url: &str, since: Option<f64>) -> PyResult<Py<PyAny>> {
        to_py(py, &self.inner.find(url, since))
    }

    #[pyo3(signature = (url, since=None, timeout=None, grace=10.0))]
    fn wait_final(
        &self,
        py: Python<'_>,
        url: String,
        since: Option<f64>,
        timeout: Option<f64>,
        grace: f64,
    ) -> PyResult<Py<PyAny>> {
        let (watcher, timeout) = (self.inner.clone(), duration(timeout)?);
        let status = interruptible(py, move || watcher.wait_final(&url, since, timeout, grace, |_| {}))?;
        to_py(py, &status)
    }
}

/// Calls a Python function with the request as a dict; raising marks the job failed.
struct PyDownloader(Py<PyAny>);

impl Downloader for PyDownloader {
    fn download(&self, req: &SendLinkRequest) -> Result<(), String> {
        Python::attach(|py| {
            let d = PyDict::new(py);
            let fill = || -> PyResult<()> {
                d.set_item("url", &req.link)?;
                d.set_item("path", &req.path_to_save)?;
                d.set_item("output", &req.output)?;
                d.set_item("referrer", &req.referrer)?;
                d.set_item("cookie", &req.cookie)?;
                d.set_item("post_data", &req.post_data)?;
                d.set_item("username", &req.user)?;
                d.set_item("password", &req.password)?;
                d.set_item("user_agent", &req.user_agent)?;
                d.set_item("lflag", req.mode.lflag())
            };
            fill().and_then(|()| self.0.call1(py, (d,)).map(drop)).map_err(|e| e.to_string())
        })
    }
}

struct Config {
    opts: ServerOptions,
    log_dir: Option<PathBuf>,
    watch: bool,
    downloader: Arc<dyn Downloader>,
}

/// The agent server with its web panel, running on background threads.
#[pyclass]
struct AgentServer {
    config: Mutex<Option<Config>>,
    running: Mutex<Option<RunningServer>>,
}

#[pymethods]
impl AgentServer {
    #[new]
    #[pyo3(signature = (host="127.0.0.1".to_string(), port=8899, token=None, *, downloader=None, log_dir=None,
                        watch=true, webui=true, jobs_file=None, settings_file=None, job_ttl=3600, download_path=None,
                        verbose=false))]
    #[allow(clippy::too_many_arguments)]
    fn new(
        host: String,
        port: u16,
        token: Option<String>,
        downloader: Option<Py<PyAny>>,
        log_dir: Option<PathBuf>,
        watch: bool,
        webui: bool,
        jobs_file: Option<PathBuf>,
        settings_file: Option<PathBuf>,
        job_ttl: u64,
        download_path: Option<String>,
        verbose: bool,
    ) -> PyResult<Self> {
        let downloader: Arc<dyn Downloader> = match downloader {
            Some(f) => Arc::new(PyDownloader(f)),
            None => {
                require_com()?;
                Arc::new(idmrs::IdmDownloader { announce: verbose })
            }
        };
        let mut opts = ServerOptions {
            host,
            port,
            token,
            webui,
            job_ttl,
            jobs_file,
            settings_file,
            verbose,
            ..Default::default()
        };
        if let Some(p) = download_path {
            opts.defaults.insert("path".into(), serde_json::Value::String(p));
        }
        Ok(Self { config: Mutex::new(Some(Config { opts, log_dir, watch, downloader })), running: Mutex::new(None) })
    }

    /// Bind and serve in the background; returns the port.
    fn start(&self, py: Python<'_>) -> PyResult<u16> {
        let c = lock(&self.config).take().ok_or_else(|| IdmError::new_err("server was already started"))?;
        let server = py
            .detach(move || {
                let watcher =
                    c.watch.then(|| idmrs::LogWatcher::new(c.log_dir, 0.5)).filter(idmrs::LogWatcher::available);
                idmrs::AgentServer::new(c.downloader, c.opts, watcher)?.start()
            })
            .map_err(idm_err)?;
        let port = server.addr().port();
        *lock(&self.running) = Some(server);
        Ok(port)
    }

    #[getter]
    fn port(&self) -> Option<u16> {
        lock(&self.running).as_ref().map(|s| s.addr().port())
    }

    fn stop(&self, py: Python<'_>) {
        let server = lock(&self.running).take();
        // The worker may need the GIL to finish a Python downloader.
        py.detach(move || drop(server));
    }

    /// Start (if needed) and block until Ctrl+C.
    fn serve_forever(&self, py: Python<'_>) -> PyResult<()> {
        if lock(&self.running).is_none() {
            self.start(py)?;
        }
        while lock(&self.running).is_some() {
            py.detach(|| std::thread::sleep(Duration::from_millis(200)));
            if let Err(e) = py.check_signals() {
                self.stop(py);
                return Err(e);
            }
        }
        Ok(())
    }

    fn __enter__(slf: Py<Self>, py: Python<'_>) -> PyResult<Py<Self>> {
        slf.borrow(py).start(py)?;
        Ok(slf)
    }

    #[pyo3(signature = (*_args))]
    fn __exit__(&self, py: Python<'_>, _args: &Bound<'_, pyo3::types::PyTuple>) {
        self.stop(py);
    }
}

impl Drop for AgentServer {
    fn drop(&mut self) {
        let server = lock(&self.running).take();
        if server.is_some() {
            Python::attach(|py| py.detach(move || drop(server)));
        }
    }
}

#[pymodule]
fn _idmrs(m: &Bound<'_, PyModule>) -> PyResult<()> {
    m.add("__version__", env!("CARGO_PKG_VERSION"))?;
    m.add("IdmError", m.py().get_type::<IdmError>())?;
    m.add("AgentError", m.py().get_type::<AgentError>())?;
    m.add_function(wrap_pyfunction!(send_link, m)?)?;
    m.add_function(wrap_pyfunction!(require_com, m)?)?;
    m.add_function(wrap_pyfunction!(bring_to_top, m)?)?;
    m.add_function(wrap_pyfunction!(set_panel_password, m)?)?;
    m.add_class::<AgentClient>()?;
    m.add_class::<LogWatcher>()?;
    m.add_class::<AgentServer>()?;
    Ok(())
}
