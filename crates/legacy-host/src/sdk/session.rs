//! Borrowed SDK session handles. Only the parent creates Telegram connections.
use pyo3::{
    exceptions::{PyConnectionError, PyNotImplementedError},
    prelude::*,
    types::{PyDict, PyTuple},
};
use std::sync::atomic::{AtomicBool, AtomicI32, Ordering};

use crate::protocol::Wire;

#[pyfunction(signature=(client, connection_id))]
pub(super) fn _business_query<'py>(
    client: &Bound<'py, PyAny>,
    connection_id: &Bound<'py, PyAny>,
) -> PyResult<Bound<'py, PyAny>> {
    let py = client.py();
    if client.getattr("session")?.is_none() {
        return Err(PyConnectionError::new_err("Client is not connected"));
    }
    if connection_id.is_truthy()?
        && client
            .getattr("business_connections")?
            .call_method1("get", (connection_id,))?
            .is_none()
    {
        let fields = PyDict::new(py);
        fields.set_item("connection_id", connection_id)?;
        return py
            .import("pyrogram.raw.functions.account")?
            .getattr("GetBotBusinessConnection")?
            .call((), Some(&fields));
    }
    Ok(py.None().into_bound(py))
}

#[pyclass(frozen)]
pub(super) struct Session {
    endpoint: Py<PyAny>,
    disconnected: Py<PyAny>,
    primary: bool,
    // SDK executor threads may stop a borrowed handle while its owner is
    // submitting another request. No mutable PyCell borrow spans Python code.
    stopped: AtomicBool,
    dc_id: AtomicI32,
    #[pyo3(get)]
    is_media: bool,
}

#[pymethods]
impl Session {
    #[getter]
    fn dc_id(&self) -> Option<i32> {
        let dc = self.dc_id.load(Ordering::Relaxed);
        (dc != 0).then_some(dc)
    }

    fn is_connected(&self, py: Python<'_>) -> PyResult<bool> {
        Ok(!self.stopped.load(Ordering::Relaxed)
            && !self
                .disconnected
                .bind(py)
                .call_method0("done")?
                .is_truthy()?)
    }

    #[getter]
    fn disconnected(&self, py: Python<'_>) -> PyResult<Py<PyAny>> {
        Ok(py
            .import("asyncio")?
            .call_method1("shield", (&self.disconnected,))?
            .unbind())
    }

    #[pyo3(signature=(query, **options))]
    fn invoke<'py>(
        slf: &Bound<'py, Self>,
        query: &Bound<'py, PyAny>,
        options: Option<&Bound<'py, PyDict>>,
    ) -> PyResult<Bound<'py, PyAny>> {
        Self::submit(slf, "invoke", &(query,).into_pyobject(slf.py())?, options)
    }

    #[pyo3(signature=(request, ordered=false))]
    fn send<'py>(
        slf: &Bound<'py, Self>,
        request: &Bound<'py, PyAny>,
        ordered: bool,
    ) -> PyResult<Bound<'py, PyAny>> {
        Self::submit(
            slf,
            "send",
            &(request, ordered).into_pyobject(slf.py())?,
            None,
        )
    }

    fn borrow_sender<'py>(
        slf: &Bound<'py, Self>,
        home: i32,
        dc_id: i32,
    ) -> PyResult<Bound<'py, Self>> {
        let primary = slf.borrow();
        primary.check(slf.py())?;
        if dc_id == home {
            return Ok(slf.clone());
        }
        primary.secondary(slf.py(), Some(dc_id), false)
    }

    fn stop<'py>(slf: &Bound<'py, Self>) -> PyResult<Bound<'py, PyAny>> {
        let py = slf.py();
        // Pyrogram Session.stop is a coroutine even when called outside a
        // running loop. Retire the handle only when the caller awaits it.
        py.import("_pagermaid_legacy_sdk")?.call_method1(
            "account_call",
            (slf.getattr("_stop")?, PyTuple::empty(py), PyDict::new(py)),
        )
    }

    fn _stop(&self, py: Python<'_>) -> PyResult<Py<PyAny>> {
        // The shared primary is borrowed. A temporary or secondary handle
        // can retire locally without disconnecting that primary.
        if !self.primary {
            self.stopped.store(true, Ordering::Relaxed);
        }
        self.endpoint.call_method0(py, "stop")
    }
}

impl Session {
    fn submit<'py>(
        slf: &Bound<'py, Self>,
        name: &str,
        args: &Bound<'py, PyTuple>,
        options: Option<&Bound<'py, PyDict>>,
    ) -> PyResult<Bound<'py, PyAny>> {
        let py = slf.py();
        let session = slf.try_borrow()?;
        session.check(py)?;
        let aio = py.import("asyncio")?;
        let owner = session.disconnected.bind(py).call_method0("get_loop")?;
        let caller = aio.call_method0("get_running_loop").ok();
        if caller
            .as_ref()
            .is_some_and(|event_loop| event_loop.is(&owner))
        {
            return session.endpoint.bind(py).call_method(name, args, options);
        }
        // The wire creates its receipt on the owner loop. Call the checked
        // method there, so replacing the account before submission also
        // invalidates this handle. A bare call stays awaitable outside asyncio.
        let kwargs = options.cloned().unwrap_or_else(|| PyDict::new(py));
        let call = py
            .import("_pagermaid_legacy_sdk")?
            .call_method1("account_call", (slf.getattr(name)?, args, kwargs))?;
        if caller.is_none() {
            return Ok(call);
        }
        let receipt = aio.call_method1("run_coroutine_threadsafe", (call, owner))?;
        aio.call_method1("wrap_future", (receipt,))
    }

    fn secondary<'py>(
        &self,
        py: Python<'py>,
        dc_id: Option<i32>,
        media: bool,
    ) -> PyResult<Bound<'py, Self>> {
        let endpoint = self
            .endpoint
            .bind(py)
            .getattr("wire")?
            .call_method1("endpoint", (dc_id,))?;
        Bound::new(
            py,
            Self {
                endpoint: endpoint.unbind(),
                disconnected: self.disconnected.clone_ref(py),
                primary: false,
                stopped: AtomicBool::new(false),
                dc_id: AtomicI32::new(dc_id.unwrap_or_default()),
                is_media: media,
            },
        )
    }

    fn check(&self, py: Python<'_>) -> PyResult<()> {
        if !self.is_connected(py)? {
            return Err(PyConnectionError::new_err("The managed session is closed"));
        }
        Ok(())
    }
}

pub(crate) fn replace(
    client: &Bound<'_, PyAny>,
    modify: &Bound<'_, PyAny>,
    wire: &Bound<'_, Wire>,
    disconnected: &Bound<'_, PyAny>,
    connected: bool,
) -> PyResult<()> {
    let py = client.py();
    for cache in ["sessions", "media_sessions", "business_connections"] {
        client.getattr(cache)?.call_method0("clear")?;
    }
    let session = if connected {
        Bound::new(
            py,
            Session {
                endpoint: wire.call_method0("endpoint")?.unbind(),
                disconnected: disconnected.clone().unbind(),
                primary: true,
                stopped: AtomicBool::new(false),
                dc_id: AtomicI32::new(0),
                is_media: false,
            },
        )?
        .into_any()
    } else {
        py.None().into_bound(py)
    };
    if connected {
        modify.setattr("_sender", &session)?;
    }
    client.setattr("session", session)
}

#[pyfunction]
#[pyo3(signature=(client, origin, home, dc_id, is_media, is_cdn, business_connection_id, info, export_authorization, server_address, port, temporary))]
#[allow(clippy::too_many_arguments)]
pub(super) fn _session_endpoint<'py>(
    client: &Bound<'py, PyAny>,
    origin: &Bound<'py, PyAny>,
    home: Option<i32>,
    dc_id: Option<i32>,
    is_media: &Bound<'py, PyAny>,
    is_cdn: &Bound<'py, PyAny>,
    business_connection_id: &Bound<'py, PyAny>,
    info: &Bound<'py, PyAny>,
    export_authorization: &Bound<'py, PyAny>,
    server_address: &Bound<'py, PyAny>,
    port: &Bound<'py, PyAny>,
    temporary: &Bound<'py, PyAny>,
) -> PyResult<Bound<'py, PyAny>> {
    if origin.is_none() || !origin.is(&client.getattr("session")?) {
        return Err(PyConnectionError::new_err(
            "Client is not connected to this session",
        ));
    }
    let primary = origin.downcast::<Session>()?;
    primary.try_borrow()?.check(client.py())?;
    if is_cdn.is_truthy()? {
        return Err(PyNotImplementedError::new_err(
            "The account backend does not expose CDN sessions",
        ));
    }
    let home = home.filter(|&id| id != 0);
    primary
        .get()
        .dc_id
        .store(home.unwrap_or_default(), Ordering::Relaxed);
    let dc = if business_connection_id.is_truthy()? {
        let connections = client.getattr("business_connections")?;
        if !info.is_none() {
            // The origin was checked after awaiting the RPC. Never populate
            // the replacement account's cache with a stale business response.
            let dc = info
                .getattr("updates")?
                .get_item(0)?
                .getattr("connection")?
                .getattr("dc_id")?;
            connections.set_item(business_connection_id, dc)?;
        }
        connections.get_item(business_connection_id)?.extract()?
    } else {
        dc_id.filter(|&id| id != 0).or(home)
    };
    let media = is_media.is_truthy()?;
    let temporary = temporary.is_truthy()?;
    if !temporary && dc == home && !media {
        return Ok(origin.clone());
    }
    let sessions = client
        .getattr(if media { "media_sessions" } else { "sessions" })?
        .downcast_into::<PyDict>()?;
    if !temporary {
        if let Some(session) = sessions.get_item(dc)? {
            if session
                .downcast::<Session>()?
                .try_borrow()?
                .is_connected(client.py())?
            {
                return Ok(session);
            }
        }
    }
    // The parent routes by DC and controls authorization. Never silently
    // turn an explicitly requested custom or unauthenticated route into its
    // ordinary authenticated account route.
    if server_address.is_truthy()? || port.is_truthy()? {
        return Err(PyNotImplementedError::new_err(
            "The parent selects the server address and port for each DC",
        ));
    }
    if dc != home && !export_authorization.is_truthy()? {
        return Err(PyNotImplementedError::new_err(
            "The parent does not expose unauthenticated secondary DC connections",
        ));
    }
    let session = primary
        .try_borrow()?
        .secondary(client.py(), dc, media)?
        .into_any();
    if !temporary {
        sessions.set_item(dc, &session)?;
    }
    Ok(session)
}
