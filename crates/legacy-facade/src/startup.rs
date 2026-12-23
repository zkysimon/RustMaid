//! Per-generation failures, actual imports, and receipts for synchronous imports.
use std::{
    collections::{BTreeMap, BTreeSet, HashMap, HashSet},
    path::{Path, PathBuf},
    sync::{Arc, Mutex, MutexGuard},
    thread::{self, ThreadId},
};

use pyo3::{
    exceptions::{PyException, PyImportError, PyMemoryError, PyRuntimeError},
    prelude::*,
    types::{PyDict, PyFunction, PyList, PySet, PyTuple},
};

use crate::registration::{CommandHandler, Owner};

#[derive(Default)]
struct Records {
    known: BTreeSet<String>,
    batch: BTreeSet<String>,
    retired: BTreeSet<String>,
    dispatched: BTreeSet<String>,
    escaped: BTreeSet<String>,
    loader_thread: Option<ThreadId>,
    errors: BTreeMap<String, String>,
    files: HashMap<PathBuf, String>,
    dependencies: BTreeMap<String, BTreeSet<String>>,
    current: Option<String>,
    fatal: Option<PyErr>,
}

impl Records {
    // A new entry can request a previously unseen submodule of an established
    // owner. Its failure and side effects belong to the current importing entry.
    fn importer(&self, owner: &str) -> Option<String> {
        if self.loader_thread != Some(thread::current().id()) {
            return None;
        }
        if self.batch.contains(owner) {
            Some(owner.to_owned())
        } else {
            self.current.clone()
        }
    }

    fn record(&mut self, owner: &str, description: String) {
        if let Some(importer) = self.importer(owner) {
            self.errors.entry(importer).or_insert(description);
        }
    }
}

#[derive(Default)]
pub(crate) struct Startup {
    records: Mutex<Records>,
}

pub(crate) fn ordinary(py: Python<'_>, err: &PyErr) -> bool {
    err.is_instance_of::<PyException>(py) && !err.is_instance_of::<PyMemoryError>(py)
}

pub(crate) struct Executing<'a> {
    state: &'a Startup,
    previous: Option<String>,
}

impl Drop for Executing<'_> {
    fn drop(&mut self) {
        self.state.records().current = self.previous.take();
    }
}

impl Startup {
    fn records(&self) -> MutexGuard<'_, Records> {
        self.records.lock().unwrap_or_else(|e| e.into_inner())
    }

    pub fn begin(&self, ids: impl IntoIterator<Item = String>) -> PyResult<()> {
        let mut r = self.records();
        if r.loader_thread.is_some() {
            return Err(PyRuntimeError::new_err(
                "legacy imports already in progress",
            ));
        }
        r.loader_thread = Some(thread::current().id());
        r.batch.extend(ids);
        Ok(())
    }

    pub fn importing(&self, id: &str) -> bool {
        self.records().batch.contains(id)
    }

    pub fn knows(&self, id: &str) -> bool {
        let r = self.records();
        r.known.contains(id) || r.batch.contains(id)
    }

    pub fn remember_cached(&self, id: String) {
        self.records().known.insert(id);
    }

    pub fn enter(&self, owner: &str) -> Option<Executing<'_>> {
        let mut records = self.records();
        if records.loader_thread != Some(thread::current().id()) || !records.batch.contains(owner) {
            return None;
        }
        let previous = records.current.replace(owner.to_owned());
        Some(Executing {
            state: self,
            previous,
        })
    }

    pub fn executing(&self) -> Option<String> {
        let r = self.records();
        if r.loader_thread == Some(thread::current().id()) {
            r.current.clone()
        } else {
            None
        }
    }

    pub fn loading(&self) -> bool {
        self.records().loader_thread == Some(thread::current().id())
    }

    pub fn record(&self, owner: &str, description: String) {
        self.records().record(owner, description);
    }

    pub fn record_file(&self, owner: &str, file: &Path, error: &PyErr) {
        let description = format!("{}: {error}", file.display());
        let mut records = self.records();
        records
            .files
            .entry(file.to_owned())
            .or_insert_with(|| description.clone());
        records.record(owner, description);
    }

    pub fn file_error(&self, file: &Path) -> Option<String> {
        self.records().files.get(file).cloned()
    }
    pub fn failed(&self, id: &str) -> bool {
        self.records().errors.contains_key(id)
    }

    pub fn mark_escaped(&self, id: &str) {
        self.records().escaped.insert(id.to_owned());
    }

    pub fn escaped(&self, id: &str) -> bool {
        self.records().escaped.contains(id)
    }

    pub fn mark_dispatched(&self, id: &str) {
        self.records().dispatched.insert(id.to_owned());
    }

    pub fn was_dispatched(&self, id: &str) -> bool {
        self.records().dispatched.contains(id)
    }

    pub fn retired(&self, id: &str) -> bool {
        self.records().retired.contains(id)
    }

    pub fn retire(&self, id: &str) {
        self.records().retired.insert(id.to_owned());
    }

    pub fn activate_fresh(&self, id: &str) {
        let mut records = self.records();
        records.retired.remove(id);
        records.dispatched.remove(id);
        records.escaped.remove(id);
        records.known.insert(id.to_owned());
    }

    pub fn check(&self, id: &str) -> PyResult<()> {
        let records = self.records();
        if records.retired.contains(id) {
            return Err(PyImportError::new_err(format!(
                "legacy plugin {id:?} was unloaded"
            )));
        }
        if let Some(message) = records.errors.get(id) {
            return Err(PyImportError::new_err(format!(
                "legacy plugin {id:?} failed: {message}"
            )));
        }
        Ok(())
    }

    pub fn dependency(&self, owner: &str, target: &str) {
        let mut records = self.records();
        if let Some(importer) = records.importer(owner).filter(|id| id != target) {
            records
                .dependencies
                .entry(importer)
                .or_default()
                .insert(target.to_owned());
        }
    }

    /// A plugin can catch a nested import exception, including an error in our
    /// own setup or cleanup. Such a generation must never be published.
    pub fn infrastructure(&self, py: Python<'_>, error: PyErr) -> PyErr {
        let mut r = self.records();
        if r.loader_thread == Some(thread::current().id()) && r.fatal.is_none() {
            r.fatal = Some(error.clone_ref(py));
        }
        error
    }

    pub fn check_infrastructure(&self, py: Python<'_>) -> PyResult<()> {
        self.records()
            .fatal
            .as_ref()
            .map_or(Ok(()), |e| Err(e.clone_ref(py)))
    }

    /// A successful member of a circular import can hold a partially initialized
    /// module. Invalidate all real importers without evaluating any code again.
    pub fn propagate(&self) {
        let mut r = self.records();
        if r.errors.is_empty() {
            return;
        }
        loop {
            let invalid: Vec<_> = r
                .dependencies
                .iter()
                .filter_map(|(owner, deps)| {
                    if r.errors.contains_key(owner) {
                        return None;
                    }
                    let dependency = deps.iter().find(|dep| r.errors.contains_key(*dep))?;
                    Some((
                        owner.clone(),
                        format!("depends on failed legacy plugin {dependency:?}"),
                    ))
                })
                .collect();
            if invalid.is_empty() {
                break;
            }
            r.errors.extend(invalid);
        }
    }

    pub fn issues<'py>(&self, py: Python<'py>) -> PyResult<Bound<'py, PyList>> {
        let issues = PyList::empty(py);
        let errors = self.records().errors.clone();
        for (owner, error) in errors {
            let row = PyDict::new(py);
            row.set_item("family", "legacy")?;
            row.set_item("plugin", owner)?;
            row.set_item("error", error)?;
            issues.append(row)?;
        }
        Ok(issues)
    }

    pub fn issue_count(&self) -> usize {
        self.records().errors.len()
    }

    pub fn finish(&self) {
        let mut r = self.records();
        let batch = std::mem::take(&mut r.batch);
        r.known.extend(batch);
        r.loader_thread = None;
        r.fatal = None;
        r.dependencies.clear();
        r.current = None;
    }
}

type HookKey = (usize, usize);
struct HookUse {
    prior: bool,
    owners: BTreeSet<String>,
}

struct JobUse {
    _job: Py<PyAny>,
    owner: String,
    previous: Option<Py<PyAny>>,
}

/// Hold the exact objects until commit to prevent object-address reuse. A
/// failed import may have added a pending job with the same ID as a healthy one.
#[pyclass]
pub(crate) struct Journal {
    state: Arc<Startup>,
    hooks: Mutex<HashMap<HookKey, (Py<PyAny>, Py<PyAny>, HookUse)>>,
    jobs: Mutex<HashMap<usize, JobUse>>,
}

impl Journal {
    pub fn new(state: Arc<Startup>) -> Self {
        Self {
            state,
            hooks: Mutex::default(),
            jobs: Mutex::default(),
        }
    }

    fn remember_job(&self, job: &Bound<'_, PyAny>, owner: String, previous: Option<Py<PyAny>>) {
        self.jobs
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .entry(job.as_ptr() as usize)
            .or_insert_with(|| JobUse {
                _job: job.clone().unbind(),
                owner,
                previous,
            });
    }
}

#[pymethods]
impl Journal {
    fn factory<'py>(
        slf: &Bound<'py, Self>,
        members: &Bound<'py, PyAny>,
        factory: &Bound<'py, PyAny>,
    ) -> PyResult<Bound<'py, PyAny>> {
        let decorator = factory.call0()?;
        slf.py()
            .import("functools")?
            .call_method1("partial", (slf.getattr("hook")?, members, decorator))
    }

    fn hook<'py>(
        &self,
        members: &Bound<'py, PyAny>,
        decorator: &Bound<'py, PyAny>,
        callback: &Bound<'py, PyAny>,
    ) -> PyResult<Bound<'py, PyAny>> {
        let Some(owner) = self.state.executing() else {
            return decorator.call1((callback,));
        };
        let prior = members.contains(callback)?;
        let result = decorator.call1((callback,))?;
        let key = (members.as_ptr() as usize, callback.as_ptr() as usize);
        let mut hooks = self.hooks.lock().unwrap_or_else(|e| e.into_inner());
        let entry = hooks.entry(key).or_insert_with(|| {
            (
                members.clone().unbind(),
                callback.clone().unbind(),
                HookUse {
                    prior,
                    owners: BTreeSet::new(),
                },
            )
        });
        if !prior {
            entry.2.prior = false;
            entry.2.owners.clear();
        }
        entry.2.owners.insert(owner);
        Ok(result)
    }

    #[pyo3(signature=(original,*args,**kwargs))]
    fn add_job<'py>(
        &self,
        original: &Bound<'py, PyAny>,
        args: &Bound<'py, PyTuple>,
        kwargs: Option<&Bound<'py, PyDict>>,
    ) -> PyResult<Bound<'py, PyAny>> {
        let job = original.call(args, kwargs)?;
        if let Some(owner) = self.state.executing() {
            self.remember_job(&job, owner, None);
        }
        Ok(job)
    }
    // A running APScheduler replaces a live job immediately, unlike its cold
    // pending-job list. Capture the exact predecessor while its store is locked.
    fn store_job<'py>(
        &self,
        scheduler: &Bound<'py, PyAny>,
        original: &Bound<'py, PyAny>,
        job: &Bound<'py, PyAny>,
        jobstore_alias: &str,
        replace_existing: bool,
    ) -> PyResult<Bound<'py, PyAny>> {
        let args = (job, jobstore_alias, replace_existing);
        let Some(owner) = self.state.executing().filter(|_| replace_existing) else {
            return original.call1(args);
        };
        let previous = scheduler.call_method1("get_job", (job.getattr("id")?, jobstore_alias))?;
        let result = original.call1(args)?;
        if !previous.is_none() && !previous.is(job) {
            self.remember_job(job, owner, Some(previous.unbind()));
        }
        Ok(result)
    }
}

struct Patch<'py> {
    target: Bound<'py, PyAny>,
    name: &'static str,
    original: Option<Bound<'py, PyAny>>,
    installed: Bound<'py, PyAny>,
}

pub(crate) struct Tracking<'py> {
    patches: Vec<Patch<'py>>,
    journal: Bound<'py, Journal>,
}

impl<'py> Tracking<'py> {
    pub fn start(
        py: Python<'py>,
        journal: Bound<'py, Journal>,
        shared: &Bound<'py, PyDict>,
        hook: &Bound<'py, PyAny>,
    ) -> PyResult<Self> {
        let mut tracking = Self {
            patches: Vec::new(),
            journal,
        };
        let partial = py.import("functools")?.getattr("partial")?;
        let scheduler = shared
            .get_item("scheduler")?
            .ok_or_else(|| PyRuntimeError::new_err("missing shared scheduler"))?;
        let add = partial.call1((
            tracking.journal.getattr("add_job")?,
            scheduler.getattr("add_job")?,
        ))?;
        tracking.set(&scheduler, "add_job", add)?;
        let store = partial.call1((
            tracking.journal.getattr("store_job")?,
            &scheduler,
            scheduler.getattr("_real_add_job")?,
        ))?;
        tracking.set(&scheduler, "_real_add_job", store)?;
        let sets = shared
            .get_item("hook_functions")?
            .ok_or_else(|| PyRuntimeError::new_err("missing hook registry"))?;
        let staticmethod = py.import("builtins")?.getattr("staticmethod")?;
        for (name, phase) in [
            ("on_startup", "startup"),
            ("on_shutdown", "shutdown"),
            ("command_preprocessor", "command_pre"),
            ("command_postprocessor", "command_post"),
            ("process_error", "process_error"),
            ("load_success", "load_plugins_finished"),
            ("reload_preprocessor", "reload_pre"),
        ] {
            let factory = partial.call1((
                tracking.journal.getattr("factory")?,
                sets.get_item(phase)?,
                hook.getattr(name)?,
            ))?;
            tracking.set(hook, name, staticmethod.call1((factory,))?)?;
        }
        Ok(tracking)
    }

    fn set(
        &mut self,
        target: &Bound<'py, PyAny>,
        name: &'static str,
        value: Bound<'py, PyAny>,
    ) -> PyResult<()> {
        let dict = target.getattr("__dict__")?;
        let original = if dict.contains(name)? {
            Some(dict.get_item(name)?)
        } else {
            None
        };
        target.setattr(name, &value)?;
        self.patches.push(Patch {
            target: target.clone(),
            name,
            original,
            installed: value,
        });
        Ok(())
    }

    fn restore(&mut self) -> PyResult<()> {
        while let Some(p) = self.patches.pop() {
            let dict = p.target.getattr("__dict__")?;
            if dict.call_method1("get", (p.name,))?.is(&p.installed) {
                if let Some(old) = p.original {
                    p.target.setattr(p.name, old)?;
                } else {
                    p.target.delattr(p.name)?;
                }
            }
        }
        Ok(())
    }

    pub fn finish(
        mut self,
        shared: &Bound<'py, PyDict>,
        failed_scopes: &HashSet<usize>,
    ) -> PyResult<()> {
        self.restore()?;
        let journal = self.journal.borrow();
        let hook_receipts =
            std::mem::take(&mut *journal.hooks.lock().unwrap_or_else(|e| e.into_inner()));
        let job_receipts =
            std::mem::take(&mut *journal.jobs.lock().unwrap_or_else(|e| e.into_inner()));
        if failed_scopes.is_empty() {
            return Ok(());
        }
        let sets = shared
            .get_item("hook_functions")?
            .unwrap()
            .downcast_into::<PyDict>()?;
        for set in sets.values() {
            let members = set.downcast_into::<PySet>()?;
            for callback in members.iter().collect::<Vec<_>>() {
                let key = (members.as_ptr() as usize, callback.as_ptr() as usize);
                let abandoned = hook_receipts.get(&key).is_some_and(|(_, _, use_)| {
                    !use_.prior && use_.owners.iter().all(|id| journal.state.failed(id))
                });
                if abandoned || failed_callable(&callback, failed_scopes)? {
                    members.discard(&callback)?;
                }
            }
        }
        let scheduler = shared.get_item("scheduler")?.unwrap();
        let lock = scheduler.getattr("_jobstores_lock")?;
        lock.call_method0("acquire")?;
        let clean = (|| -> PyResult<()> {
            let rejected = |job: &Bound<'_, PyAny>| -> PyResult<bool> {
                if job_receipts
                    .get(&(job.as_ptr() as usize))
                    .is_some_and(|receipt| journal.state.failed(&receipt.owner))
                {
                    return Ok(true);
                }
                failed_callable(&job.getattr("func")?, failed_scopes)
            };
            let pending = scheduler
                .getattr("_pending_jobs")?
                .downcast_into::<PyList>()?;
            for i in (0..pending.len()).rev() {
                if rejected(&pending.get_item(i)?.get_item(0)?)? {
                    pending.del_item(i)?;
                }
            }
            if scheduler.getattr("running")?.is_truthy()? {
                for job in scheduler.call_method0("get_jobs")?.try_iter()? {
                    let job = job?;
                    if !rejected(&job)? {
                        continue;
                    }
                    let id = job.getattr("id")?;
                    let store = job.getattr("_jobstore_alias")?;
                    let current = scheduler.call_method1("get_job", (&id, &store))?;
                    if current.is(&job)
                        || (!current.is_none()
                            && failed_callable(&current.getattr("func")?, failed_scopes)?)
                    {
                        let mut previous = job_receipts
                            .get(&(job.as_ptr() as usize))
                            .and_then(|receipt| receipt.previous.as_ref());
                        while let Some(prior) = previous {
                            if !rejected(prior.bind(job.py()))? {
                                break;
                            }
                            previous = job_receipts
                                .get(&(prior.as_ptr() as usize))
                                .and_then(|receipt| receipt.previous.as_ref());
                        }
                        if let Some(prior) = previous {
                            scheduler.call_method1("_real_add_job", (prior, store, true))?;
                        } else {
                            scheduler.call_method1("remove_job", (id, store))?;
                        }
                    }
                }
            }
            Ok(())
        })();
        lock.call_method0("release")?;
        clean
    }
}

impl Drop for Tracking<'_> {
    fn drop(&mut self) {
        let _ = self.restore();
    }
}

/// Also cover direct insertion into the public hook sets. A name or a queued
/// job ID alone is insufficient evidence that an object belongs to a plugin.
pub(crate) fn failed_callable(
    callback: &Bound<'_, PyAny>,
    failed_scopes: &HashSet<usize>,
) -> PyResult<bool> {
    let py = callback.py();
    let mut target = callback.clone();
    let method = py.import("types")?.getattr("MethodType")?;
    let partial = py.import("functools")?.getattr("partial")?;
    for _ in 0..16 {
        if let Ok(handler) = target.downcast::<CommandHandler>() {
            return Ok(failed_scopes.contains(&handler.borrow().owner_key()));
        }
        if target.is_instance_of::<PyFunction>() {
            let globals = target.getattr("__globals__")?.downcast_into::<PyDict>()?;
            if globals.get_item("__pagermaid_owner__")?.is_some_and(|v| {
                v.is_instance_of::<Owner>() && failed_scopes.contains(&(v.as_ptr() as usize))
            }) {
                return Ok(true);
            }
            if let Some(wrapped) = target
                .getattr("__dict__")?
                .downcast_into::<PyDict>()?
                .get_item("__wrapped__")?
            {
                target = wrapped;
                continue;
            }
            return Ok(false);
        }
        if target.is_instance(&method)? {
            target = target.getattr("__func__")?;
        } else if target.is_instance(&partial)? {
            target = target.getattr("func")?;
        } else {
            break;
        }
    }
    Ok(false)
}
